use super::{collect, line_start_offsets, Collector};

mod operator_emission_tests {
    use super::collect;
    use crate::mutator::Operator;
    use std::path::Path;

    fn ops_for(source: &str) -> Vec<Operator> {
        collect(Path::new("test.py"), source)
            .unwrap()
            .into_iter()
            .map(|m| m.operator)
            .collect()
    }

    fn contains(source: &str, op: Operator) -> bool {
        ops_for(source).contains(&op)
    }

    #[test]
    fn key_is_def_relative_and_survives_edits_elsewhere() {
        let keys = |src: &str| -> Vec<String> {
            collect(Path::new("m.py"), src)
                .unwrap()
                .into_iter()
                .map(|m| m.key)
                .collect()
        };
        let src = "LIMIT = 1 + 2\n\ndef bar(x):\n    return x >= 18\n";
        let before = keys(src);
        assert!(
            before.contains(&"m.py::bar@25:boundary-shift:>=->>".to_string()),
            "{before:?}"
        );
        // Module level: the key is the id.
        let ids: Vec<String> = collect(Path::new("m.py"), src)
            .unwrap()
            .into_iter()
            .filter(|m| m.line == 1)
            .map(|m| m.id)
            .collect();
        assert!(!ids.is_empty() && ids.iter().all(|id| before.contains(id)));
        // A comment and a module-level line above `bar` move every id, not
        // `bar`'s keys.
        let edited = format!("# note\nOTHER = 3\n{src}");
        let after = keys(&edited);
        for k in before.iter().filter(|k| k.contains("::bar@")) {
            assert!(after.contains(k), "{k} lost after an unrelated edit");
        }
    }

    #[test]
    fn optional_drop_only_on_optional_names_and_attrs() {
        let ms = collect(Path::new("t.py"), "x: typing.Optional[int] = 1\n").unwrap();
        assert!(ms
            .iter()
            .any(|m| m.operator == Operator::OptionalTypeDrop && m.replacement == "int"));
        // A subscript on a call is neither a name nor an attribute.
        assert!(!contains("x: f()[int] = 1\n", Operator::OptionalTypeDrop));
    }

    #[test]
    fn two_tuple_with_starred_keeps_the_plain_element() {
        let ms = collect(Path::new("t.py"), "x = (a, *b)\n").unwrap();
        assert!(
            !ms.iter().any(|m| m.operator == Operator::PositionalDrop),
            "dropping either element would leave a lone starred expr"
        );
        // A list may shrink to the starred element.
        assert!(contains("x = [a, *b]\n", Operator::PositionalDrop));
    }

    #[test]
    fn float_zero_and_huge_floats_skip_no_op_mutants() {
        let zero: Vec<_> = collect(Path::new("t.py"), "x = 0.0\n").unwrap();
        assert!(!zero.iter().any(|m| m.operator == Operator::NumberToZero));
        let huge: Vec<_> = collect(Path::new("t.py"), "x = 1e16\n").unwrap();
        assert!(!huge.iter().any(|m| m.operator == Operator::NumberShift));
        assert!(huge.iter().any(|m| m.operator == Operator::NumberToZero));
    }

    #[test]
    fn arith_op_swap_fires() {
        assert!(contains("x = a + b\n", Operator::ArithOpSwap));
        assert!(contains("x = a * b\n", Operator::ArithOpSwap));
        assert!(contains("x = a & b\n", Operator::ArithOpSwap));
    }

    #[test]
    fn compare_and_boundary_fire() {
        let ops = ops_for("if a < b:\n    pass\n");
        assert!(ops.contains(&Operator::CompareOpSwap));
        assert!(ops.contains(&Operator::BoundaryShift));
    }

    #[test]
    fn bool_op_swap_fires() {
        assert!(contains("x = a and b\n", Operator::BoolOpSwap));
        assert!(contains("x = a or b\n", Operator::BoolOpSwap));
    }

    /// `(operator, byte offset, original, replacement)` for each mutant of `op`.
    fn sites(source: &str, op: Operator) -> Vec<(u32, String, String)> {
        collect(Path::new("test.py"), source)
            .unwrap()
            .into_iter()
            .filter(|m| m.operator == op)
            .map(|m| (u32::from(m.range.start()), m.original, m.replacement))
            .collect()
    }

    #[test]
    fn dropped_elements_take_exactly_one_comma() {
        let drops = |src: &str, op| -> Vec<String> {
            sites(src, op)
                .into_iter()
                .map(|(_, orig, _)| orig)
                .collect()
        };
        // The comma before; only the first element takes the one after, with
        // the whitespace up to the next element.
        assert_eq!(
            drops("x = [a , b,\n  c]\n", Operator::PositionalDrop),
            ["a , ", ", b", ",\n  c"]
        );
        assert_eq!(
            drops("f(k=1,  j=2)\n", Operator::KeywordArgDrop),
            ["k=1,  ", ",  j=2"]
        );
        // No comma on either side.
        assert_eq!(drops("f(k=1 )\n", Operator::KeywordArgDrop), ["k=1"]);
        assert_eq!(
            drops("x = {a, b}\n", Operator::PositionalDrop),
            ["a, ", ", b"]
        );
        for single in ["x = [a]\n", "x = {a}\n"] {
            assert!(drops(single, Operator::PositionalDrop).is_empty());
        }
    }

    #[test]
    fn decorator_drop_takes_the_whole_line() {
        let src = "class C:\n    @prop  # why\n    def f(self):\n        pass\n";
        assert_eq!(
            sites(src, Operator::RemoveDecorator),
            [(9, "    @prop  # why\n".into(), String::new())]
        );
        assert_eq!(
            sites("@reg\nclass C:\n    pass\n", Operator::RemoveDecorator),
            [(0, "@reg\n".into(), String::new())]
        );
    }

    #[test]
    fn async_strip_takes_the_keyword_and_its_whitespace() {
        let src = "async def f():\n    async  with a:\n        pass\n    async for x in y:\n        pass\n";
        assert_eq!(
            sites(src, Operator::AsyncWithToSync),
            [(19, "async  ".into(), String::new())]
        );
        assert_eq!(
            sites(src, Operator::AsyncForToSync)[0].1,
            "async ",
            "just the keyword"
        );
    }

    #[test]
    fn swaps_name_the_exact_token_and_its_replacement() {
        let one = |src: &str, op| {
            let mut s = sites(src, op);
            assert_eq!(s.len(), 1, "{src}: {s:?}");
            let (_, orig, repl) = s.remove(0);
            format!("{orig} -> {repl}")
        };
        assert_eq!(one("x = 1 * -y\n", Operator::UnaryOpSwap), "- -> +");
        assert_eq!(one("x = 1 * +y\n", Operator::UnaryOpSwap), "+ -> -");
        assert_eq!(
            one("x = True\n", Operator::ConstantReplace),
            "True -> False"
        );
        assert_eq!(
            one("x = False\n", Operator::ConstantReplace),
            "False -> True"
        );
        assert_eq!(
            one("x = \"\"\n", Operator::ConstantReplace),
            "\"\" -> \"fermut\""
        );
        assert!(!contains("x = 'hi'\n", Operator::ConstantReplace));
        assert_eq!(
            one("while x:\n    break\n", Operator::BreakContinueSwap),
            "break -> continue"
        );
        assert_eq!(
            one("while x:\n    continue\n", Operator::BreakContinueSwap),
            "continue -> break"
        );
    }

    /// 2^53: `v + 1.0` rounds back to `v`, `v - 1.0` doesn't.
    #[test]
    fn float_at_the_precision_edge_only_shifts_down() {
        assert_eq!(
            repls_for("x = 9_007_199_254_740_992.0\n", Operator::NumberShift),
            ["9007199254740991.0"]
        );
    }

    #[test]
    fn only_a_bitor_annotation_is_a_union() {
        assert!(contains(
            "def f(x: int | None): pass\n",
            Operator::OptionalTypeDrop
        ));
        assert!(!contains(
            "def f(x: int & None): pass\n",
            Operator::OptionalTypeDrop
        ));
    }

    #[test]
    fn exception_swap_skips_identity() {
        // Fuzz find: `except Exception` -> `Exception` is an unkillable no-op.
        assert!(!contains(
            "try:\n    pass\nexcept Exception:\n    pass\n",
            Operator::ExceptionClassSwap
        ));
        assert!(contains(
            "try:\n    pass\nexcept ValueError:\n    pass\n",
            Operator::ExceptionClassSwap
        ));
    }

    #[test]
    fn nested_binop_mutates_each_operator_once() {
        // Regression: a node-wide search resolved the outer `+` to the inner
        // one, emitting the inner site twice and never the outer.
        let src = "x = f(a + 1) + b\n";
        let got = sites(src, Operator::ArithOpSwap);
        let inner = src.find("+").unwrap() as u32;
        let outer = src.rfind("+").unwrap() as u32;
        assert_eq!(
            got,
            vec![
                (outer, "+".into(), "-".into()),
                (inner, "+".into(), "-".into()),
            ]
        );
    }

    #[test]
    fn bool_op_site_is_the_keyword_not_an_identifier() {
        // Regression: `and` was found inside the identifier `brand`.
        let src = "x = brand and y\n";
        let at = src.find(" and ").unwrap() as u32 + 1;
        assert_eq!(
            sites(src, Operator::BoolOpSwap),
            vec![(at, "and".into(), "or".into())]
        );
    }

    #[test]
    fn bool_op_chain_mutates_every_operator() {
        let src = "x = a or b or c\n";
        let first = src.find("or").unwrap() as u32;
        let second = src.rfind("or").unwrap() as u32;
        let got: Vec<u32> = sites(src, Operator::BoolOpSwap)
            .into_iter()
            .map(|(at, ..)| at)
            .collect();
        assert_eq!(got, vec![first, second]);
    }

    #[test]
    fn operator_inside_string_literal_is_not_the_site() {
        // Regression: `"*" * n` resolved to the `*` inside the string.
        let src = "x = \"*\" * n\n";
        let at = src.find(" * ").unwrap() as u32 + 1;
        assert_eq!(
            sites(src, Operator::ArithOpSwap),
            vec![(at, "*".into(), "/".into())]
        );
    }

    /// Source shapes that trip a node-wide lexeme search: operators inside
    /// identifiers, strings, f-strings, comments and nested/chained operands.
    const OPERATOR_SITE_CORPUS: &str = r#"
def f(brand, color, origin, a, b, c, xs, n, d):
    x = brand and color or origin
    y = f(a + 1) + b + c - d * n * 2
    z = "*" * n + "%s" % a + f"{a + b}" + "a and b"
    w = (a  # a + b or c
         - b)
    if a < b <= c and not (xs in d or b is not None):
        n += a - (b // c)
    v = [i for i in xs if i > a and i < b]
    return brand if color else origin or a % b ** c
"#;

    #[test]
    fn operator_swap_sites_are_real_operator_tokens() {
        // Invariant: every operator-swap mutant must sit exactly on an
        // operator/keyword token, never inside a name, string or comment,
        // and no two mutants may share a site+replacement. Guards every
        // emitter that locates an operator lexeme in source text, not just
        // the shapes the targeted regression tests above pin.
        use ruff_python_parser::parse_module;
        use ruff_text_size::Ranged;
        use std::collections::HashSet;

        let parsed = parse_module(OPERATOR_SITE_CORPUS).unwrap();
        let op_tokens: Vec<_> = parsed
            .tokens()
            .iter()
            .filter(|t| t.kind().is_operator() || t.kind().is_keyword())
            .map(|t| t.range())
            .collect();
        let starts: HashSet<_> = op_tokens.iter().map(|r| r.start()).collect();
        let ends: HashSet<_> = op_tokens.iter().map(|r| r.end()).collect();

        let mutants = collect(Path::new("test.py"), OPERATOR_SITE_CORPUS).unwrap();
        let swaps: Vec<_> = mutants
            .iter()
            .filter(|m| {
                matches!(
                    m.operator,
                    Operator::ArithOpSwap
                        | Operator::BoolOpSwap
                        | Operator::CompareOpSwap
                        | Operator::BoundaryShift
                        | Operator::AugAssignSwap
                )
            })
            .collect();
        assert!(swaps.len() > 20, "corpus should exercise many sites");

        let mut seen = std::collections::HashSet::new();
        for m in swaps {
            assert!(
                starts.contains(&m.range.start()) && ends.contains(&m.range.end()),
                "mutant not on an operator token: {}",
                m.describe()
            );
            assert!(
                seen.insert((m.range, m.operator, m.replacement.clone())),
                "duplicate mutant: {}",
                m.describe()
            );
        }
    }

    #[test]
    fn operator_in_comment_between_operands_is_skipped() {
        let src = "x = (a  # a + b or c\n     - b)\n";
        let at = src.rfind("- b").unwrap() as u32;
        assert_eq!(
            sites(src, Operator::ArithOpSwap),
            vec![(at, "-".into(), "+".into())]
        );
    }

    #[test]
    fn parenthesised_operands_still_resolve() {
        let src = "x = (a + 1) * (b - 2)\n";
        let star = src.find("*").unwrap() as u32;
        assert!(sites(src, Operator::ArithOpSwap)
            .iter()
            .any(|(at, orig, _)| *at == star && orig == "*"));
        let src = "y = (p and q) or (r)\n";
        let or = src.find(" or ").unwrap() as u32 + 1;
        assert!(sites(src, Operator::BoolOpSwap)
            .iter()
            .any(|(at, orig, _)| *at == or && orig == "or"));
    }

    #[test]
    fn compare_keyword_ops_resolve_in_gap() {
        let src = "x = item not in items\n";
        let at = src.find("not in").unwrap() as u32;
        assert_eq!(
            sites(src, Operator::CompareOpSwap),
            vec![(at, "not in".into(), "in".into())]
        );
    }

    #[test]
    fn aug_assign_swap_fires() {
        assert!(contains("x += 1\n", Operator::AugAssignSwap));
        assert!(contains("x &= 1\n", Operator::AugAssignSwap));
    }

    #[test]
    fn unary_op_swap_fires() {
        assert!(contains("x = -a\n", Operator::UnaryOpSwap));
        assert!(contains("if not flag:\n    pass\n", Operator::UnaryOpSwap));
        assert!(contains("x = ~a\n", Operator::UnaryOpSwap));
    }

    #[test]
    fn not_removal_keeps_operand_parens() {
        assert_eq!(
            sites("x = not (a or b)\n", Operator::UnaryOpSwap),
            vec![(4, "not ".into(), "".into())]
        );
        assert_eq!(
            sites("x = not(a)\n", Operator::UnaryOpSwap),
            vec![(4, "not".into(), "".into())]
        );
    }

    #[test]
    fn number_shift_and_zero_and_neg_fire() {
        let ops = ops_for("x = 42\n");
        assert!(ops.contains(&Operator::NumberShift));
        assert!(ops.contains(&Operator::NumberToZero));
        assert!(ops.contains(&Operator::NumberToNeg));
    }

    #[test]
    fn zero_literal_does_not_emit_to_zero_or_neg() {
        let ops = ops_for("x = 0\n");
        assert!(ops.contains(&Operator::NumberShift));
        assert!(!ops.contains(&Operator::NumberToZero));
        assert!(!ops.contains(&Operator::NumberToNeg));
    }

    fn repls_for(source: &str, op: Operator) -> Vec<String> {
        collect(Path::new("test.py"), source)
            .unwrap()
            .into_iter()
            .filter(|m| m.operator == op)
            .map(|m| m.replacement)
            .collect()
    }

    #[test]
    fn float_shift_stays_a_float() {
        // Regression: `5.0 + 1.0` stringified to `6`, changing the literal from
        // float to int. Shifts must keep the decimal point.
        let repls = repls_for("x = 5.0\n", Operator::NumberShift);
        assert!(repls.contains(&"6.0".to_string()), "{repls:?}");
        assert!(repls.contains(&"4.0".to_string()), "{repls:?}");
        assert_eq!(
            repls_for("x = 5.0\n", Operator::NumberToNeg),
            vec!["-5.0".to_string()]
        );
    }

    #[test]
    fn non_integer_float_shift_is_unchanged() {
        let repls = repls_for("x = 1.5\n", Operator::NumberShift);
        assert!(repls.contains(&"2.5".to_string()), "{repls:?}");
        assert!(repls.contains(&"0.5".to_string()), "{repls:?}");
    }

    #[test]
    fn large_float_emits_no_value_identical_shift() {
        // Regression: `1e16` is past f64 integer precision, so `v + 1.0 == v`
        // and `v - 1.0 == v`. The old code pushed both shifts anyway → two
        // value-identical no-op mutants, each a guaranteed false Survived that
        // deflates the score. Both shifts must be suppressed; only the still-
        // meaningful to-zero / negate mutants remain.
        assert!(
            repls_for("x = 1e16\n", Operator::NumberShift).is_empty(),
            "a precision-saturated float must emit no shift mutants"
        );
        let ops = ops_for("x = 1e16\n");
        assert!(ops.contains(&Operator::NumberToZero), "{ops:?}");
        assert!(ops.contains(&Operator::NumberToNeg), "{ops:?}");
    }

    #[test]
    fn underscored_decimal_literal_mutates() {
        // Regression: `1_000` failed both i64 and f64 parse → zero mutants.
        let repls = repls_for("x = 1_000\n", Operator::NumberShift);
        assert!(repls.contains(&"1001".to_string()), "{repls:?}");
        assert!(repls.contains(&"999".to_string()), "{repls:?}");
    }

    #[test]
    fn int_literal_above_i64_max_mutates() {
        // Regression: `99999999999999999999` (> i64::MAX) overflowed
        // `i64::from_str_radix`, pushed nothing, and the float branch was
        // unreachable (it's the `else` of `split_radix`) → zero mutants. The
        // i128 fallthrough must produce int-typed shifts, keeping the base.
        let repls = repls_for("x = 99999999999999999999\n", Operator::NumberShift);
        assert!(
            repls.contains(&"100000000000000000000".to_string()),
            "{repls:?}"
        );
        assert!(
            repls.contains(&"99999999999999999998".to_string()),
            "{repls:?}"
        );
        assert_eq!(
            repls_for("x = 99999999999999999999\n", Operator::NumberToNeg),
            vec!["-99999999999999999999".to_string()]
        );
    }

    #[test]
    fn hex_literal_above_i64_max_mutates_preserving_base() {
        // The same overflow path for a based literal: an 0x value past i64::MAX
        // must still shift while keeping its `0x` prefix.
        let repls = repls_for("x = 0xFFFFFFFFFFFFFFFF\n", Operator::NumberShift);
        assert!(
            repls.contains(&"0x10000000000000000".to_string()),
            "{repls:?}"
        );
        assert!(
            repls.contains(&"0xFFFFFFFFFFFFFFFE".to_string()),
            "{repls:?}"
        );
    }

    #[test]
    fn hex_literal_mutates_preserving_base() {
        let repls = repls_for("x = 0xFF\n", Operator::NumberShift);
        assert!(repls.contains(&"0x100".to_string()), "{repls:?}");
        assert!(repls.contains(&"0xFE".to_string()), "{repls:?}");
    }

    #[test]
    fn binary_literal_mutates_preserving_base() {
        let repls = repls_for("x = 0b1\n", Operator::NumberShift);
        assert!(repls.contains(&"0b10".to_string()), "{repls:?}");
        assert!(repls.contains(&"0b0".to_string()), "{repls:?}");
    }

    #[test]
    fn octal_literal_mutates_preserving_base() {
        let repls = repls_for("x = 0o17\n", Operator::NumberShift);
        assert!(repls.contains(&"0o20".to_string()), "{repls:?}");
        assert!(repls.contains(&"0o16".to_string()), "{repls:?}");
    }

    #[test]
    fn exponent_literal_mutates_as_float() {
        let repls = repls_for("x = 1e3\n", Operator::NumberShift);
        assert!(repls.contains(&"1001.0".to_string()), "{repls:?}");
        assert!(repls.contains(&"999.0".to_string()), "{repls:?}");
    }

    #[test]
    fn imaginary_literal_is_skipped() {
        assert!(!ops_for("x = 1j\n").contains(&Operator::NumberShift));
    }

    #[test]
    fn line_of_maps_each_statement_to_its_own_line() {
        // Regression: `line_of` was an O(n) rescan of the source per call and
        // was rewritten to a binary search over precomputed line-start offsets.
        // Verify the line mapping stays exact across multiple lines, including
        // a blank line and an indented body (offsets past several newlines).
        let src = "a = 1\n\nb = 2\nif a:\n    c = 3\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let line_of = |lit: &str| {
            mutants
                .iter()
                .find(|m| m.original == lit && m.operator == Operator::NumberShift)
                .unwrap_or_else(|| panic!("no NumberShift for {lit}"))
                .line
        };
        assert_eq!(line_of("1"), 1);
        assert_eq!(line_of("2"), 3);
        assert_eq!(line_of("3"), 5);
    }

    #[test]
    fn constant_replace_fires() {
        assert!(contains("x = True\n", Operator::ConstantReplace));
        assert!(contains("x = False\n", Operator::ConstantReplace));
    }

    #[test]
    fn string_ops_fire() {
        let ops = ops_for("x = \"hello\"\n");
        assert!(ops.contains(&Operator::StringToEmpty));
        assert!(ops.contains(&Operator::StringSentinel));
    }

    #[test]
    fn empty_string_not_mutated_by_to_empty_or_sentinel() {
        let ops = ops_for("x = \"\"\n");
        assert!(!ops.contains(&Operator::StringToEmpty));
        assert!(!ops.contains(&Operator::StringSentinel));
    }

    #[test]
    fn bytes_sentinel_fires() {
        assert!(contains("x = b\"hi\"\n", Operator::BytesSentinel));
    }

    #[test]
    fn return_value_to_none_fires() {
        assert!(contains(
            "def f():\n    return 1\n",
            Operator::ReturnValueToNone
        ));
    }

    #[test]
    fn return_none_not_mutated() {
        let ops = ops_for("def f():\n    return None\n");
        assert!(!ops.contains(&Operator::ReturnValueToNone));
    }

    #[test]
    fn break_continue_swap_fires() {
        let src = "for x in items:\n    if x < 0:\n        break\n    continue\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::BreakContinueSwap));
    }

    #[test]
    fn not_insertion_fires() {
        assert!(contains("if x:\n    pass\n", Operator::NotInsertion));
        assert!(contains("while x:\n    pass\n", Operator::NotInsertion));
        assert!(contains("assert x\n", Operator::NotInsertion));
    }

    #[test]
    fn header_mutants_point_at_the_function_body() {
        let src = "@trace\n\
                   def f(x=5, *, flag: bool = False) -> int:\n\
                   \x20   \"\"\"Doc.\"\"\"\n\
                   \x20   def g(y=1):\n\
                   \x20       return y + 1\n\
                   \x20   return x + 1\n";
        let ms = collect(Path::new("m.py"), src).unwrap();
        let body = |op: Operator| -> Vec<u32> {
            ms.iter()
                .filter(|m| m.operator == op)
                .map(|m| m.body_line)
                .collect()
        };
        // Header of f: decorator, defaults. Line 4 = `def g`, f's first
        // statement after the docstring.
        assert_eq!(body(Operator::RemoveDecorator), vec![4]);
        let defaults: Vec<u32> = body(Operator::DefaultArgToNone);
        assert_eq!(defaults, vec![4, 4, 5], "f's two defaults, then g's");
        // Body mutants (`+` in both returns) carry none.
        assert_eq!(body(Operator::ArithOpSwap), vec![0, 0]);
    }

    #[test]
    fn remove_decorator_fires() {
        let src = "@trace\ndef f():\n    pass\n";
        assert!(contains(src, Operator::RemoveDecorator));
    }

    #[test]
    fn default_arg_to_none_fires() {
        assert!(contains(
            "def f(x=5):\n    pass\n",
            Operator::DefaultArgToNone
        ));
    }

    #[test]
    fn default_already_none_not_mutated() {
        let ops = ops_for("def f(x=None):\n    pass\n");
        assert!(!ops.contains(&Operator::DefaultArgToNone));
    }

    #[test]
    fn lambda_body_to_none_fires() {
        assert!(contains(
            "f = lambda x: x * x\n",
            Operator::LambdaBodyToNone
        ));
    }

    #[test]
    fn slice_bound_drop_fires() {
        let ops = ops_for("x = a[1:n]\n");
        assert!(ops.contains(&Operator::SliceBoundDrop));
    }

    #[test]
    fn slice_step_mutate_fires() {
        let ops = ops_for("x = a[::2]\n");
        assert!(ops.contains(&Operator::SliceStepMutate));
    }

    #[test]
    fn assign_value_to_none_fires() {
        assert!(contains("x = 1 + 2\n", Operator::AssignValueToNone));
    }

    #[test]
    fn keyword_arg_drop_fires() {
        let ops = ops_for("f(x=1, y=2)\n");
        assert!(ops.contains(&Operator::KeywordArgDrop));
    }

    #[test]
    fn arg_to_none_fires_on_positional_and_keyword() {
        let ops = ops_for("f(a, b, key=value)\n");
        // One ArgToNone per non-None positional and per keyword value.
        let n = ops.iter().filter(|o| **o == Operator::ArgToNone).count();
        assert_eq!(n, 3, "expected a→None, b→None, value→None");
    }

    #[test]
    fn arg_to_none_skips_none_args_and_splats() {
        // Already-None arg and *args/**kwargs splats must not emit ArgToNone.
        let ops = ops_for("f(None, *rest, k=None, **kw)\n");
        assert!(!ops.contains(&Operator::ArgToNone));
    }

    #[test]
    fn logger_name_arg_not_mutated() {
        // getLogger(None) / getLogger() still return a working logger.
        for src in [
            "logger = logging.getLogger(__name__)\n",
            "logger = getLogger(__name__)\n",
            "log = structlog.get_logger(__name__)\n",
        ] {
            let ops = ops_for(src);
            assert!(!ops.contains(&Operator::ArgToNone), "{src}");
            assert!(!ops.contains(&Operator::PositionalDrop), "{src}");
        }
        // Other args to getLogger, and __name__ elsewhere, still mutate.
        assert!(contains("logging.getLogger('x')\n", Operator::ArgToNone));
        assert!(contains("f(__name__)\n", Operator::ArgToNone));
    }

    #[test]
    fn none_to_value_fires() {
        assert!(contains("x = None\n", Operator::NoneToValue));
        assert!(contains(
            "def f(a=None):\n    pass\n",
            Operator::NoneToValue
        ));
        assert!(contains("if x is None:\n    pass\n", Operator::NoneToValue));
    }

    #[test]
    fn none_to_value_in_identity_compare_compiles_without_warning() {
        let src = "if x is None or None is not y:\n    pass\nz = None\n";
        let repls: Vec<String> = collect(Path::new("t.py"), src)
            .unwrap()
            .into_iter()
            .filter(|m| m.operator == Operator::NoneToValue)
            .map(|m| m.replacement.to_string())
            .collect();
        assert_eq!(repls, ["str()", "str()", "\"\""]);
    }

    #[test]
    fn fstring_to_empty_fires() {
        assert!(contains("x = f\"{a} hello\"\n", Operator::StringToEmpty));
    }

    #[test]
    fn parity_expr_to_none_fires_on_call_attr_subscript() {
        assert!(contains("x = foo(a)\n", Operator::ExprToNone));
        assert!(contains("x = obj.attr\n", Operator::ExprToNone));
        assert!(contains("x = data[key]\n", Operator::ExprToNone));
    }

    #[test]
    fn parity_expr_to_none_skips_store_targets() {
        let ops = ops_for("obj.attr = 1\nd[k] = 2\n");
        assert!(!ops.contains(&Operator::ExprToNone));
    }

    #[test]
    fn parity_positional_drop_fires() {
        assert!(contains("f(a, b)\n", Operator::PositionalDrop));
        assert!(contains("x = [1, 2, 3]\n", Operator::PositionalDrop));
        assert!(contains("x = (1, 2)\n", Operator::PositionalDrop));
    }

    #[test]
    fn positional_drop_skips_pair_tuple_with_starred() {
        // `(a, *d)` → `(*d)` doesn't parse (fuzz crash, cmpcap.py).
        assert!(!contains("x = (a, *d)\n", Operator::PositionalDrop));
        assert!(contains("x = (a, b, *d)\n", Operator::PositionalDrop));
    }

    #[test]
    fn parity_positional_drop_never_leaves_lone_starred_tuple() {
        // Fuzz crash: `(repo, *d)` → `(*d)` doesn't parse.
        for src in ["x = (a, *d)\n", "x = a, *d\n", "x = (*d, a)\n"] {
            for m in collect(Path::new("t.py"), src).unwrap() {
                let patched = crate::patch_source(src, m.range, &m.replacement);
                assert!(
                    ruff_python_parser::parse_module(&patched).is_ok(),
                    "{m:?} → {patched}"
                );
            }
        }
        assert!(contains("x = [a, *d]\n", Operator::PositionalDrop));
    }

    #[test]
    fn parity_string_case_swap_fires() {
        assert!(ops_for("x = \"Hello\"\n").contains(&Operator::StringCaseSwap));
    }

    #[test]
    fn parity_string_case_swap_skips_escapes() {
        assert!(!ops_for("x = \"a\\nb\"\n").contains(&Operator::StringCaseSwap));
    }

    #[test]
    fn dict_item_drop_fires_only_when_multi_item() {
        assert!(contains("d = {'a': 1, 'b': 2}\n", Operator::DictItemDrop));
        let ops = ops_for("d = {'a': 1}\n");
        assert!(!ops.contains(&Operator::DictItemDrop));
    }

    #[test]
    fn await_drop_fires() {
        let src = "async def f():\n    x = await g()\n    return x\n";
        assert!(contains(src, Operator::AwaitDrop));
    }

    #[test]
    fn await_drop_removes_only_the_await_keyword() {
        // The mutant must splice out `await ` and leave the operand, producing
        // valid Python: `x = g()`.
        let src = "async def f():\n    x = await g()\n    return x\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let m = mutants
            .iter()
            .find(|m| m.operator == Operator::AwaitDrop)
            .expect("await-drop mutant");
        assert!(
            m.original.starts_with("await"),
            "original should span the await keyword: {:?}",
            m.original
        );
        assert_eq!(m.replacement, "");
    }

    #[test]
    fn async_for_to_sync_fires() {
        let src = "async def f(it):\n    async for x in it:\n        pass\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let m = mutants
            .iter()
            .find(|m| m.operator == Operator::AsyncForToSync)
            .expect("async-for-to-sync mutant");
        assert!(m.original.starts_with("async"));
        assert_eq!(m.replacement, "");
    }

    #[test]
    fn sync_for_does_not_emit_async_strip() {
        let ops = ops_for("for x in items:\n    pass\n");
        assert!(!ops.contains(&Operator::AsyncForToSync));
    }

    #[test]
    fn async_with_to_sync_fires() {
        let src = "async def f(cm):\n    async with cm as c:\n        pass\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let m = mutants
            .iter()
            .find(|m| m.operator == Operator::AsyncWithToSync)
            .expect("async-with-to-sync mutant");
        assert!(m.original.starts_with("async"));
        assert_eq!(m.replacement, "");
    }

    #[test]
    fn sync_with_does_not_emit_async_strip() {
        let ops = ops_for("with open('f') as fh:\n    pass\n");
        assert!(!ops.contains(&Operator::AsyncWithToSync));
    }

    #[test]
    fn match_guard_negate_fires_only_on_guarded_cases() {
        let src = "def f(x):\n    match x:\n        case n if n > 0:\n            return 1\n        case _:\n            return 0\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let guard: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == Operator::MatchGuardNegate)
            .collect();
        // Exactly one case has a guard (`if n > 0`); the wildcard has none.
        assert_eq!(guard.len(), 1);
        assert_eq!(guard[0].original, "n > 0");
        assert_eq!(guard[0].replacement, "not (n > 0)");
    }

    #[test]
    fn replacement_never_fuses_with_adjacent_keyword() {
        // Fuzz crash: `if~x` -> `ifnot (~x)`. Every mutant must still parse.
        let src = "def f(x):\n    if~x:\n        return~x\n    while~x:\n        pass\n";
        for m in collect(Path::new("test.py"), src).unwrap() {
            let patched = crate::patch_source(src, m.range, &m.replacement);
            assert!(
                ruff_python_parser::parse_module(&patched).is_ok(),
                "{m:?}:\n{patched}"
            );
        }
    }

    #[test]
    fn raise_from_drop_fires_and_is_experimental() {
        let src = "def f():\n    try:\n        pass\n    except ValueError as e:\n        raise RuntimeError('x') from e\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let m = mutants
            .iter()
            .find(|m| m.operator == Operator::RaiseFromDrop)
            .expect("raise-from-drop mutant");
        // Range covers ` from e`, replacement empty → `raise RuntimeError('x')`.
        assert!(m.original.contains("from e"), "original: {:?}", m.original);
        assert_eq!(m.replacement, "");
        assert!(Operator::RaiseFromDrop.is_experimental());
    }

    #[test]
    fn raise_from_none_is_also_dropped() {
        let src = "def f():\n    raise RuntimeError('x') from None\n";
        assert!(contains(src, Operator::RaiseFromDrop));
    }

    #[test]
    fn plain_raise_does_not_emit_from_drop() {
        let ops = ops_for("def f():\n    raise RuntimeError('x')\n");
        assert!(!ops.contains(&Operator::RaiseFromDrop));
    }

    #[test]
    fn numeric_type_swap_fires_on_param_and_return_annotations() {
        let src = "def f(a: int, b: float) -> int:\n    return a\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let swaps: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == Operator::NumericTypeSwap)
            .collect();
        // a: int→float, b: float→int, return int→float.
        assert_eq!(swaps.len(), 3);
        assert!(swaps
            .iter()
            .any(|m| m.original == "int" && m.replacement == "float"));
        assert!(swaps
            .iter()
            .any(|m| m.original == "float" && m.replacement == "int"));
    }

    #[test]
    fn numeric_type_swap_ignores_runtime_int_call() {
        // A runtime `int(x)` must NOT be mutated — only annotations.
        let ops = ops_for("def f(x):\n    return int(x)\n");
        assert!(!ops.contains(&Operator::NumericTypeSwap));
    }

    #[test]
    fn optional_type_drop_fires_on_subscript_and_union() {
        let src = "def f(a: Optional[int], b: str | None) -> None:\n    return None\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let drops: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == Operator::OptionalTypeDrop)
            .collect();
        assert_eq!(drops.len(), 2, "Optional[int]→int and (str | None)→str");
        assert!(drops.iter().any(|m| m.replacement == "int"));
        assert!(drops.iter().any(|m| m.replacement == "str"));
    }

    #[test]
    fn optional_drop_recurses_into_inner_numeric() {
        // `Optional[int]` must ALSO yield the inner int→float swap, at the
        // int's own range — two independent mutants.
        let src = "def f(a: Optional[int]):\n    return a\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::OptionalTypeDrop));
        assert!(ops.contains(&Operator::NumericTypeSwap));
    }

    #[test]
    fn container_type_swap_fires_bare_and_subscripted() {
        let src = "def f(a: list, b: set[int]) -> tuple:\n    return b\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let swaps: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == Operator::ContainerTypeSwap)
            .collect();
        // a: list→tuple, b: set→frozenset (subscript value), return tuple→list.
        assert_eq!(swaps.len(), 3);
        assert!(swaps
            .iter()
            .any(|m| m.original == "list" && m.replacement == "tuple"));
        assert!(swaps
            .iter()
            .any(|m| m.original == "set" && m.replacement == "frozenset"));
        assert!(swaps
            .iter()
            .any(|m| m.original == "tuple" && m.replacement == "list"));
    }

    #[test]
    fn container_type_swap_ignores_runtime_list_call() {
        let ops = ops_for("def f(x):\n    return list(x)\n");
        assert!(!ops.contains(&Operator::ContainerTypeSwap));
    }

    #[test]
    fn ann_assign_annotation_is_mutated() {
        // Module-level `x: int = 0` — annotation mutated, AND the value is still
        // reached by the generic pass (no regression from the annotation guard).
        let ops = ops_for("x: int = 0\n");
        assert!(ops.contains(&Operator::NumericTypeSwap));
        assert!(
            ops.contains(&Operator::NumberShift),
            "value 0 still mutates"
        );
    }

    #[test]
    fn type_annotation_ops_are_experimental() {
        for op in [
            Operator::NumericTypeSwap,
            Operator::OptionalTypeDrop,
            Operator::ContainerTypeSwap,
        ] {
            assert!(op.is_experimental(), "{op:?} must be experimental");
        }
    }

    #[test]
    fn nested_container_annotation_mutates_each_layer() {
        // `list[Optional[int]]`: container swap on `list`, optional drop on
        // Optional[int], numeric swap on the inner int — one mutant per layer.
        let src = "def f(a: list[Optional[int]]):\n    return a\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::ContainerTypeSwap));
        assert!(ops.contains(&Operator::OptionalTypeDrop));
        assert!(ops.contains(&Operator::NumericTypeSwap));
    }

    #[test]
    fn dict_annotation_slice_tuple_recurses_without_container_swap() {
        // `dict` is a two-arg generic, deliberately absent from the container
        // swap table — but its slice tuple `str, Optional[int]` must still
        // recurse so the inner Optional/int mutate.
        let src = "def f(a: dict[str, Optional[int]]):\n    return a\n";
        let ops = ops_for(src);
        assert!(
            !ops.contains(&Operator::ContainerTypeSwap),
            "dict not swapped"
        );
        assert!(ops.contains(&Operator::OptionalTypeDrop));
        assert!(ops.contains(&Operator::NumericTypeSwap));
    }

    #[test]
    fn annotation_union_does_not_emit_generic_mutants() {
        // The generic expr pass recurses into annotations, but `str | None`
        // must NOT collect an arith swap on `|` or a none-to-value on `None`
        // (both raise at def-time). Only the annotation operators apply.
        let src = "def f(a: str | None):\n    return a\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::OptionalTypeDrop));
        assert!(
            !ops.contains(&Operator::ArithOpSwap),
            "no `|`→`&` in annotation"
        );
        assert!(
            !ops.contains(&Operator::NoneToValue),
            "no none-to-value in annotation"
        );
    }

    #[test]
    fn runtime_binop_outside_annotation_still_mutates() {
        // The annotation guard must be scoped: a real `a | b` in the body still
        // gets the arith swap.
        let ops = ops_for("def f(a, b):\n    return a | b\n");
        assert!(ops.contains(&Operator::ArithOpSwap));
    }

    #[test]
    fn annotation_non_union_literals_still_mutate() {
        // The union guard is scoped to `|` nodes only — a `Literal[N]` value and
        // `Annotated[...]` metadata elsewhere in an annotation still get the
        // generic mutations they got before the guard existed.
        assert!(
            ops_for("from typing import Literal\ndef f(x: Literal[0]):\n    return x\n")
                .contains(&Operator::NumberShift)
        );
        assert!(
            ops_for("def f(a: Annotated[int, some(0)]):\n    return a\n")
                .contains(&Operator::NumberShift),
            "Annotated metadata literal still mutates"
        );
    }

    #[test]
    fn async_for_omits_loop_count_mutants() {
        // `async for` emits only the async-strip; the loop-count mutants (`[]` /
        // `[next(iter(...))]`) are not async-iterable and are suppressed.
        let src = "async def f(it):\n    async for x in it:\n        pass\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::AsyncForToSync));
        assert!(!ops.contains(&Operator::ZeroIterationForLoop));
        assert!(!ops.contains(&Operator::OneIterationForLoop));
    }

    #[test]
    fn async_for_body_and_iter_still_mutate() {
        // Skipping loop-count on async-for must not stop the generic walk: the
        // iter expression and loop body still produce their mutants.
        let src = "async def f(it):\n    async for x in foo(it):\n        return x\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::AsyncForToSync));
        assert!(
            ops.contains(&Operator::ArgToNone),
            "iter arg `it` still mutates"
        );
        assert!(
            ops.contains(&Operator::ReturnValueToNone),
            "loop body still mutates"
        );
    }

    #[test]
    fn literal_arm_of_union_still_mutates() {
        // The union guard is token-precise: in `Literal[0] | None` only the `|`
        // and `None` are suppressed — the `0` inside the `Literal` arm still
        // gets its NumberShift (parity with pre-annotation-guard behaviour).
        let src = "from typing import Literal\ndef f(x: Literal[0] | None):\n    return x\n";
        let ops = ops_for(src);
        assert!(
            ops.contains(&Operator::NumberShift),
            "Literal value still mutates"
        );
        assert!(ops.contains(&Operator::OptionalTypeDrop));
        assert!(
            !ops.contains(&Operator::ArithOpSwap),
            "union `|` still suppressed"
        );
        assert!(
            !ops.contains(&Operator::NoneToValue),
            "union `None` still suppressed"
        );
    }

    #[test]
    fn optional_type_drop_fires_on_qualified_typing_optional() {
        // `typing.Optional[int]` (attribute form) must drop like the bare name.
        let src = "import typing\ndef f(a: typing.Optional[int]):\n    return a\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let drop = mutants
            .iter()
            .find(|m| m.operator == Operator::OptionalTypeDrop)
            .expect("qualified Optional should drop");
        assert_eq!(drop.replacement, "int");
    }

    #[test]
    fn experimental_for_loop_ops_fire() {
        let ops = ops_for("for x in items:\n    pass\n");
        assert!(ops.contains(&Operator::ZeroIterationForLoop));
        assert!(ops.contains(&Operator::OneIterationForLoop));
    }

    #[test]
    fn experimental_exception_ops_fire() {
        let src = "try:\n    pass\nexcept ValueError:\n    pass\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::ExceptionClassSwap));
        assert!(ops.contains(&Operator::BareExcept));
    }

    #[test]
    fn except_with_name_does_not_emit_bare_except() {
        let src = "try:\n    pass\nexcept ValueError as e:\n    pass\n";
        let ops = ops_for(src);
        assert!(!ops.contains(&Operator::BareExcept));
        assert!(ops.contains(&Operator::ExceptionClassSwap));
    }

    #[test]
    fn function_docstring_not_mutated() {
        let src = "def f():\n    \"\"\"docstring\"\"\"\n    return 1\n";
        let ops = ops_for(src);
        // ReturnValueToNone fires (on 1), NumberShift fires.
        // ConstantReplace + StringToEmpty + StringSentinel must NOT fire on the docstring.
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let on_docstring: Vec<_> = mutants
            .iter()
            .filter(|m| m.original.contains("docstring"))
            .collect();
        assert!(
            on_docstring.is_empty(),
            "docstring should not be mutated: {:?}",
            on_docstring
        );
        // Sanity: other mutations on the function body still emit.
        assert!(ops.contains(&Operator::ReturnValueToNone));
    }

    #[test]
    fn stmt_line_is_the_head_of_a_multi_line_statement() {
        // Three constant elements, so CPython folds the literal onto line 1
        // and no test context ever lands on lines 2-4. Every mutant there must
        // carry stmt_line 1 or the coverage filter drops it as uncovered with
        // no test able to rescue it. Fewer than three elements would still be
        // traced per line, and would not exhibit the bug this pins.
        let src = "ITEMS = [\n    \"read\",\n    \"write\",\n    \"admin\",\n]\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();

        let on_elements: Vec<_> = mutants.iter().filter(|m| m.line > 1).collect();
        assert!(
            !on_elements.is_empty(),
            "expected string mutants on the element lines"
        );
        for m in on_elements {
            assert_eq!(m.stmt_line, 1, "{}", m.describe());
        }
    }

    #[test]
    fn stmt_line_equals_line_for_single_line_statements() {
        let src = "x = 1 + 2\ny = 3 + 4\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        assert!(!mutants.is_empty());
        for m in &mutants {
            assert_eq!(m.stmt_line, m.line, "{}", m.describe());
        }
    }

    #[test]
    fn stmt_line_uses_the_innermost_enclosing_statement() {
        // The `return` on line 3 must not inherit the `def` on line 1, and the
        // multi-line `return` tuple on lines 5-6 must map back to line 5.
        let src =
            "def f(a):\n    if a:\n        return 1 + 2\n    return (\n        3 + 4,\n    )\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();

        let inner = mutants
            .iter()
            .find(|m| m.line == 3 && m.original == "+")
            .expect("arith mutant on line 3");
        assert_eq!(inner.stmt_line, 3);

        let wrapped = mutants
            .iter()
            .find(|m| m.line == 5 && m.original == "+")
            .expect("arith mutant on line 5");
        assert_eq!(wrapped.stmt_line, 4, "head of the multi-line return");
    }

    #[test]
    fn ignore_all_marker_suppresses_every_op_on_line() {
        let src = "x = 1 + 2  # fermut: ignore\ny = 3 + 4\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        assert!(mutants.iter().all(|m| m.line != 1));
        assert!(mutants.iter().any(|m| m.line == 2));
    }

    #[test]
    fn ignore_specific_op_only_suppresses_that_op() {
        let src = "x = 1 + 2  # fermut: ignore[arith-op-swap]\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        assert!(mutants.iter().all(|m| m.operator != Operator::ArithOpSwap));
        assert!(mutants.iter().any(|m| m.operator == Operator::NumberShift));
    }

    #[test]
    fn module_docstring_not_mutated() {
        let src = "\"\"\"module docstring\"\"\"\nx = 1\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        let on_docstring: Vec<_> = mutants
            .iter()
            .filter(|m| m.original.contains("module docstring"))
            .collect();
        assert!(on_docstring.is_empty());
    }

    #[test]
    fn attribute_docstring_not_mutated() {
        // A string after a field is a bare expression statement, not the
        // body's first statement, and is just as dead at runtime.
        let src = "class C:\n    x: int = 0\n    \"\"\"attr doc\"\"\"\n    y = b\"raw\"\n    b\"bytes doc\"\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        assert!(
            mutants.iter().all(|m| !m.original.contains("doc")),
            "{:?}",
            mutants.iter().map(|m| m.describe()).collect::<Vec<_>>()
        );
        // The bytes value in a real assignment still mutates.
        assert!(mutants.iter().any(|m| m.original.contains("raw")));
    }

    #[test]
    fn nested_bare_string_not_mutated() {
        let src = "def f(a):\n    if a:\n        \"note\"\n        return \"live\"\n";
        let mutants = collect(Path::new("test.py"), src).unwrap();
        assert!(mutants.iter().all(|m| !m.original.contains("note")));
        assert!(mutants.iter().any(|m| m.original.contains("live")));
    }

    #[test]
    fn bare_fstring_statement_still_mutated() {
        // `{}` expressions inside an f-string can have side effects.
        let src = "x = 1\nf\"{g()}\"\n";
        let ops = ops_for(src);
        assert!(ops.contains(&Operator::StringToEmpty));
    }
}

mod id_invariant_tests {
    //! Mutant ids are the cache key. Two invariants must hold or the result
    //! cache silently misattributes outcomes:
    //!
    //! 1. **Stability**: identical input → identical id set. Re-collecting
    //!    must never reshuffle ids, otherwise warm-cache lookups all miss
    //!    and we re-run the whole suite.
    //! 2. **Uniqueness within a single file**: no two distinct mutants
    //!    share an id. A collision means the second mutant's outcome
    //!    overwrites the first in the cache (or vice versa, depending on
    //!    insertion order), so one of the two will silently get the wrong
    //!    cached verdict on subsequent runs.

    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use super::collect;
    use crate::mutator::Mutant;

    /// A source that exercises every operator we ship today — boundary,
    /// arith, compare, bool, aug-assign, constant, unary, container,
    /// slice — so the uniqueness invariant is stressed across the full
    /// operator catalog rather than a single op family.
    const RICH_SOURCE: &str = r#"
def f(a, b, lo, hi):
    x = a + b
    y = a * b
    z = a - b
    if a < b and lo <= hi:
        return True
    if not (a > b or lo >= hi):
        return False
    a += 1
    b -= 2
    c = [1, 2, 3, 4]
    d = (1, 2, 3)
    e = {1, 2, 3}
    s = "hello"
    n = 0
    m = -5
    return c[1:3] + d[::2]
"#;

    fn ids(mutants: &[Mutant]) -> Vec<String> {
        mutants.iter().map(|m| m.id.clone()).collect()
    }

    #[test]
    fn id_set_is_stable_across_collect_calls() {
        let a = collect(Path::new("rich.py"), RICH_SOURCE).unwrap();
        let b = collect(Path::new("rich.py"), RICH_SOURCE).unwrap();
        assert_eq!(
            ids(&a),
            ids(&b),
            "mutant ids must be deterministic between collect() invocations \
             — a reshuffle invalidates every warm-cache entry on the next run"
        );
    }

    #[test]
    fn ids_are_unique_within_a_file() {
        let mutants = collect(Path::new("rich.py"), RICH_SOURCE).unwrap();
        assert!(!mutants.is_empty(), "test corpus must produce mutants");

        // Group by id; any group with >1 entry is a collision. Build the
        // diagnostic eagerly so a failure points at the offending mutants
        // rather than just a count.
        let mut by_id: HashMap<&str, Vec<&Mutant>> = HashMap::new();
        for m in &mutants {
            by_id.entry(m.id.as_str()).or_default().push(m);
        }
        let collisions: Vec<_> = by_id.iter().filter(|(_, v)| v.len() > 1).collect();
        assert!(
            collisions.is_empty(),
            "id collisions detected — cache would misattribute outcomes:\n{}",
            collisions
                .iter()
                .map(|(id, ms)| {
                    let lines: Vec<String> = ms
                        .iter()
                        .map(|m| {
                            format!(
                                "  op={:?} range={:?} `{}`->`{}`",
                                m.operator, m.range, m.original, m.replacement
                            )
                        })
                        .collect();
                    format!("id={id}\n{}", lines.join("\n"))
                })
                .collect::<Vec<_>>()
                .join("\n---\n")
        );
    }

    #[test]
    fn collision_resistant_across_operator_choice() {
        // Defensive: even if two operators happen to propose the same
        // (range, original, replacement) tuple at the same offset — e.g. a
        // hypothetical BoundaryShift turning `<=` into `<` colliding with
        // a future ComparatorSwap doing the same — their ids must differ.
        // We can't easily synthesize this from real source today, so we
        // assert the structural invariant the id format gives us: no two
        // mutants in `RICH_SOURCE` with different operators share an id.
        let mutants = collect(Path::new("rich.py"), RICH_SOURCE).unwrap();
        let mut seen: HashSet<(String, crate::mutator::Operator)> = HashSet::new();
        for m in &mutants {
            assert!(
                seen.insert((m.id.clone(), m.operator)),
                "two mutants with the same (id, operator) pair — duplicate emission"
            );
        }
        // And the harder check: an id should map to exactly one operator,
        // otherwise distinct operators end up sharing a cache slot.
        let mut op_for_id: HashMap<&str, crate::mutator::Operator> = HashMap::new();
        for m in &mutants {
            if let Some(prev) = op_for_id.insert(m.id.as_str(), m.operator) {
                assert_eq!(
                    prev, m.operator,
                    "id `{}` produced by two distinct operators — cache would \
                     conflate their outcomes",
                    m.id
                );
            }
        }
    }
}

mod region_emission_tests {
    use super::collect;
    use crate::mutator::{Mutant, Operator};
    use std::path::Path;

    fn all(src: &str) -> Vec<Mutant> {
        collect(Path::new("t.py"), src).unwrap()
    }

    /// Every region-model mutant must splice into source that still parses.
    fn assert_region_mutants_parse(src: &str) {
        for m in all(src).into_iter().filter(|m| m.site.is_some()) {
            let patched = crate::emit::patch_source(src, m.range, &m.replacement);
            assert!(
                ruff_python_parser::parse_module(&patched).is_ok(),
                "{} → {:?} doesn't parse:\n{patched}",
                m.describe(),
                m.replacement
            );
        }
    }

    #[test]
    fn drop_mutants_parse_with_parenthesized_items() {
        // Fuzz find: AST ranges exclude wrapping parens, so dropping
        // `"k": (v)` by its bare range left a dangling `)`.
        let src = "d = {\"a\": 1, \"s\": (\n    x if y\n    else z\n)}\n\
                   l = [(a), (b)]\nt = ((a), b)\nf((a), b)\nd2 = {(k): 1, k2: 2}\n";
        for m in all(src).into_iter().filter(|m| {
            matches!(
                m.operator,
                Operator::DictItemDrop | Operator::PositionalDrop
            )
        }) {
            let patched = crate::emit::patch_source(src, m.range, &m.replacement);
            assert!(
                ruff_python_parser::parse_module(&patched).is_ok(),
                "{} doesn't parse:\n{patched}",
                m.describe()
            );
        }
    }

    fn by_op(src: &str, op: Operator) -> Vec<String> {
        let mut v: Vec<String> = all(src)
            .into_iter()
            .filter(|m| m.operator == op)
            .map(|m| m.replacement)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn operand_drops_need_a_truth_position() {
        for src in [
            "x = [i for i in y if a and b]\n",
            "x = {i for i in y if a and b}\n",
            "x = {i: 1 for i in y if a and b}\n",
            "x = f(i for i in y if a and b)\n",
            "x = not (a and b)\n",
        ] {
            assert_eq!(
                by_op(src, Operator::BoolOperandDrop),
                ["(a)", "(b)"],
                "{src}"
            );
        }
        for src in ["x = -(a and b)\n", "x = ~(a and b)\n", "x = a and b\n"] {
            assert!(by_op(src, Operator::BoolOperandDrop).is_empty(), "{src}");
        }
    }

    #[test]
    fn region_mutants_parse_with_parens_and_multiline_operands() {
        for src in [
            "if (a) < b:\n    pass\n",
            "if a < (b):\n    pass\n",
            "if ((a < b)):\n    pass\n",
            "if (x or y) and z:\n    pass\n",
            "if (x\n    or y):\n    pass\n",
            "if a and (b or\n        c):\n    pass\n",
            "while not (a and b):\n    pass\n",
            "x = [i for i in y if i > 0 and i < 9]\n",
            "assert a >= b, 'msg'\n",
            "y = 1 if a <= b else 2\n",
            "if (lambda: 1) and (c := 2):\n    pass\n",
            "match v:\n    case 1 if a and b:\n        pass\n",
        ] {
            assert_region_mutants_parse(src);
        }
    }

    /// Corpus-wide version of the re-parse check over the parity fixtures
    /// (`benchmarks/fixtures/fermut-*`, not committed everywhere). Run with
    /// `cargo test -- --ignored region_mutants_parse_across_fixture_corpus`.
    #[test]
    #[ignore]
    fn region_mutants_parse_across_fixture_corpus() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/fixtures");
        let mut checked = 0usize;
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| {
                e.path().extension().is_some_and(|x| x == "py")
                    && e.path()
                        .strip_prefix(&root)
                        .ok()
                        .and_then(|p| p.components().next())
                        .is_some_and(|c| c.as_os_str().to_string_lossy().starts_with("fermut-"))
            })
        {
            let Ok(src) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(ms) = collect(entry.path(), &src) else {
                continue;
            };
            for m in ms.into_iter().filter(|m| m.site.is_some()) {
                let patched = crate::emit::patch_source(&src, m.range, &m.replacement);
                assert!(
                    ruff_python_parser::parse_module(&patched).is_ok(),
                    "{} doesn't parse",
                    m.describe()
                );
                checked += 1;
            }
        }
        eprintln!("re-parsed {checked} region-model mutants");
    }

    #[test]
    fn ordering_compare_gets_equality_const_and_rest() {
        let src = "if a <= b:\n    pass\n";
        assert_eq!(by_op(src, Operator::RelationalToEquality), vec!["=="]);
        assert_eq!(by_op(src, Operator::CompareToConst), vec!["True"]);
        assert_eq!(by_op(src, Operator::RegionRest), vec!["!=", ">", "False"]);
        // Every mutant of the site shares the node start.
        let starts: std::collections::HashSet<u32> = all(src)
            .iter()
            .filter_map(|m| m.site)
            .map(|s| s.start)
            .collect();
        assert_eq!(starts.len(), 1);
    }

    #[test]
    fn equality_chained_and_membership_compares_are_not_modelled() {
        for src in [
            "if a == b:\n    pass\n",
            "if a < b < c:\n    pass\n",
            "if a in b:\n    pass\n",
        ] {
            let ms = all(src);
            assert!(ms.iter().all(|m| m.site.is_none()), "{src}");
            assert!(ms.iter().all(|m| !m.operator.is_profile_gated()), "{src}");
        }
    }

    #[test]
    fn bool_operand_drop_only_in_truth_position_with_two_operands() {
        assert_eq!(
            by_op("if a and b:\n    pass\n", Operator::BoolOperandDrop),
            vec!["(a)", "(b)"]
        );
        // Value position: `a or default` → `a` changes the value.
        assert!(by_op("x = a or b\n", Operator::BoolOperandDrop).is_empty());
        assert!(by_op("return a and b\n", Operator::BoolOperandDrop).is_empty());
        // 3-operand chain: more than 4 regions.
        assert!(by_op("if a and b and c:\n    pass\n", Operator::BoolOperandDrop).is_empty());
        // `a and a`: one drop, not a duplicate.
        assert_eq!(
            by_op("if a and a:\n    pass\n", Operator::BoolOperandDrop),
            vec!["(a)"]
        );
    }

    #[test]
    fn truth_position_reaches_nested_operands_and_every_context() {
        // The inner `or` is an operand of a truth-position `and`.
        let src = "if (x or y) and z:\n    pass\n";
        assert_eq!(by_op(src, Operator::BoolOpToConst), vec!["False", "True"]);
        for src in [
            "while a or b:\n    pass\n",
            "assert a or b\n",
            "y = 1 if a or b else 2\n",
            "y = not (a or b)\n",
            "y = [i for i in z if a or b]\n",
            "y = {i: 1 for i in z if a or b}\n",
            "if c:\n    pass\nelif a or b:\n    pass\n",
            "match v:\n    case 1 if a or b:\n        pass\n",
        ] {
            assert_eq!(by_op(src, Operator::BoolOpToConst), vec!["True"], "{src}");
        }
    }

    #[test]
    fn default_swaps_at_a_modelled_site_are_tagged_non_minimal() {
        let src = "if a < b:\n    pass\n";
        for m in all(src) {
            let Some(site) = m.site else { continue };
            let expect_minimal = matches!(m.replacement.as_str(), "<=" | "!=" | "False");
            assert_eq!(site.minimal, expect_minimal, "{}", m.describe());
        }
    }
}

mod helper_tests {
    use super::{line_start_offsets, Collector};
    use crate::mutator::ignore::collect_from_tokens;
    use ruff_python_parser::parse_module;

    #[test]
    fn line_starts_are_just_past_each_newline() {
        assert_eq!(line_start_offsets("a\n\nbc\n"), [0, 2, 3, 6]);
    }

    /// The gap handed to `op_range_between` always holds an operator in
    /// practice; these are its "not here" answers.
    #[test]
    fn an_operator_missing_from_the_gap_is_none() {
        let find = |gap: &str, lexeme: &str| {
            let parsed = parse_module("").unwrap();
            let c = Collector {
                file: "t.py".into(),
                source: gap,
                tokens: parsed.tokens(),
                line_starts: Vec::new(),
                out: Vec::new(),
                ignores: collect_from_tokens("", parsed.tokens()),
                annotation_ranges: Vec::new(),
                stmt_line: 0,
                body_line: 0,
                truth_positions: Default::default(),
                identity_operands: Default::default(),
                stmts: Vec::new(),
            };
            c.op_range_between(0.into(), (gap.len() as u32).into(), lexeme)
                .map(|r| (u32::from(r.start()), u32::from(r.end())))
        };
        assert_eq!(find(" ) and ", "and"), Some((3, 6)));
        assert_eq!(find("  ", "+"), None, "only trivia");
        assert_eq!(find(" # + ", "+"), None, "an unterminated comment");
        assert_eq!(find(" # +\n+ ", "+"), Some((5, 6)));
        for glued in [" andx", " and1", " and_"] {
            assert_eq!(find(glued, "and"), None, "{glued}");
        }
    }
}

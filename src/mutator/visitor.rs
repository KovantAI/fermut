//! AST traversal that emits mutation candidates.
//!
//! NOTE on ruff API: the type paths below follow `ruff_python_ast` 0.15.x.
//! If you bump the pinned tag in `Cargo.toml`, re-verify against the
//! corresponding `ruff_python_ast` source.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ruff_python_ast::{
    self as ast,
    token::{parenthesized_range, Tokens},
    visitor::source_order::{walk_expr, walk_stmt, SourceOrderVisitor},
    AnyNodeRef, Expr, Stmt,
};
use ruff_python_parser::parse_module;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::ignore::{collect_from_tokens, IgnoreMap};
use super::lexeme::{
    augop_lexeme, binop_lexeme, cmpop_lexeme, is_empty_bytes_literal, is_empty_string_literal,
    swap_string_case, wrap_with_sentinel,
};
use super::operators::{
    Operator, ARITH_SWAPS, AUG_ASSIGN_SWAPS, BOOL_SWAPS, BOUNDARY_SWAPS, COMPARE_SWAPS,
    CONSTANT_SWAPS, CONTAINER_TYPE_SWAPS,
};
use super::region::{self, LogicForm};
use super::{Mutant, SiteTag};

pub fn collect(path: &Path, source: &str) -> Result<Vec<Mutant>> {
    let parsed = parse_module(source).with_context(|| format!("parsing {}", path.display()))?;
    let module = parsed.syntax();

    let ignores = collect_from_tokens(source, parsed.tokens());

    let mut collector = Collector {
        file: path.to_path_buf(),
        source,
        tokens: parsed.tokens(),
        line_starts: line_start_offsets(source),
        out: Vec::new(),
        ignores,
        annotation_ranges: Vec::new(),
        stmt_line: 0,
        body_line: 0,
        truth_positions: HashSet::new(),
        identity_operands: HashSet::new(),
    };
    for stmt in &module.body {
        collector.visit_stmt(stmt);
    }
    let anchors = crate::ast_hash::Anchors::from_module(module);
    for m in &mut collector.out {
        m.key = match anchors.locate(m.range) {
            Some((def, rel)) => format!(
                "{}::{def}@{rel}:{}:{}->{}",
                path.display(),
                m.operator.name(),
                m.original,
                m.replacement
            ),
            None => m.id.clone(),
        };
    }
    debug_assert!(
        {
            let mut seen = std::collections::HashSet::new();
            collector.out.iter().all(|m| seen.insert(m.id.as_str()))
        },
        "duplicate mutant ids emitted for {}",
        path.display()
    );
    Ok(collector.out)
}

/// A statement that is only a plain string or bytes literal: a docstring, or
/// a "docstring" placed after an attribute. It does nothing at runtime, so every
/// mutation of it is equivalent. f-strings are excluded since their `{}`
/// expressions can have side effects.
fn is_bare_literal_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Expr(e) if matches!(e.value.as_ref(), Expr::StringLiteral(_) | Expr::BytesLiteral(_))
    )
}

/// `__name__` passed to a logger factory: `logging.getLogger(__name__)`,
/// `getLogger(__name__)`, `structlog.get_logger(__name__)`. `None` or no
/// argument still returns a working logger, so mutating it is equivalent.
fn is_logger_name_arg(func: &Expr, arg: &Expr) -> bool {
    let callee = match func {
        Expr::Name(n) => n.id.as_str(),
        Expr::Attribute(a) => a.attr.as_str(),
        _ => return false,
    };
    matches!(callee, "getLogger" | "get_logger")
        && matches!(arg, Expr::Name(n) if n.id.as_str() == "__name__")
}

/// Byte offset of the first character of each line (0-based). `line_starts[0]`
/// is always 0; entry `i` is the offset just past the `i`-th `\n`. Precomputed
/// once so `line_of` is a binary search instead of an O(n) rescan per lookup.
fn line_start_offsets(source: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    starts.extend(
        source
            .bytes()
            .enumerate()
            .filter(|&(_, b)| b == b'\n')
            .map(|(i, _)| i + 1),
    );
    starts
}

/// Classify an underscore-stripped Python integer lexeme as `(digits, radix)`
/// for [`i64::from_str_radix`]. Returns `None` for anything that isn't a plain
/// integer — floats, exponents (`1e3`), or lexemes with stray characters — so
/// the caller falls through to float parsing.
fn split_radix(cleaned: &str) -> Option<(&str, u32)> {
    if let Some(rest) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        return Some((rest, 16));
    }
    if let Some(rest) = cleaned
        .strip_prefix("0o")
        .or_else(|| cleaned.strip_prefix("0O"))
    {
        return Some((rest, 8));
    }
    if let Some(rest) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        return Some((rest, 2));
    }
    // Plain decimal only if every char is a digit; `1.5` / `1e3` fall through.
    if !cleaned.is_empty() && cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Some((cleaned, 10));
    }
    None
}

/// Format an `i128` back into a literal of the given radix, preserving the
/// `0x`/`0o`/`0b` prefix (and sign) so a shifted `0xFF` reads as `0x100`. Widened
/// past `i64` so literals above `i64::MAX` (e.g. `99999999999999999999`) still
/// produce int-typed mutants instead of being silently dropped.
fn format_int(x: i128, radix: u32) -> String {
    let (sign, mag) = if x < 0 {
        ("-", x.unsigned_abs())
    } else {
        ("", x as u128)
    };
    match radix {
        16 => format!("{sign}0x{mag:X}"),
        8 => format!("{sign}0o{mag:o}"),
        2 => format!("{sign}0b{mag:b}"),
        _ => x.to_string(),
    }
}

/// Format an `f64` as a Python float literal, ensuring a decimal point survives
/// so integer-valued results (`6.0`) don't collapse to `int` syntax (`6`) and
/// silently change the literal's type.
fn format_float(x: f64) -> String {
    let s = x.to_string();
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{s}.0")
    }
}

struct Collector<'a> {
    file: PathBuf,
    source: &'a str,
    tokens: &'a Tokens,
    /// See [`line_start_offsets`].
    line_starts: Vec<usize>,
    out: Vec<Mutant>,
    ignores: IgnoreMap,
    /// Ranges of union-annotation tokens whose generic mutation is invalid: each
    /// `|` operator (arith swap → `&`) and each `None` arm (none-to-value), both
    /// of which would raise at def-time. `push` suppresses any operator landing
    /// inside one. Scoped to those exact tokens so `Literal[N]` / `Annotated[..]`
    /// values elsewhere in the annotation still mutate. See `push`.
    annotation_ranges: Vec<TextRange>,
    /// First line of the statement currently being visited. Mutants record it
    /// so coverage lookups can fall back to the line coverage.py actually
    /// attributes execution to — see `Mutant::stmt_line`.
    stmt_line: u32,
    /// While visiting a function's header (decorators, defaults, annotations):
    /// the first line of its body, else `0`. See `Mutant::body_line`.
    body_line: u32,
    /// Ranges of expressions whose value is used only for its truth (`if`/
    /// `while`/`assert` tests, ternary tests, `not` operands, comprehension
    /// `if`s, match guards, and the operands of a `BoolOp` that is itself in
    /// truth position). Inserted by the parent before the walk reaches the
    /// child, so `emit_boolop` can tell whether `a and b` → `a` is a
    /// truth-preserving operand drop. See `region`.
    truth_positions: HashSet<TextRange>,
    /// Ranges of `is` / `is not` operands. `x is ""` compiles with a
    /// `SyntaxWarning`, an import error under `filterwarnings = error` that
    /// kills the mutant whatever the tests do; none-to-value there uses the
    /// same empty-string object spelled `str()` instead.
    identity_operands: HashSet<TextRange>,
}

/// Region tag for a mutant of a single-op ordering compare `orig` → `repl`.
fn ror_tag(start: TextSize, orig: &str, repl: &str) -> Option<SiteTag> {
    let mask = region::ror_diff(orig, repl)?;
    Some(SiteTag {
        start: start.into(),
        mask,
        minimal: region::ror_is_minimal(orig, mask),
    })
}

/// Region tag for a mutant of a 2-operand `and`/`or` in truth position.
fn logic_tag(start: TextSize, orig: LogicForm, repl: LogicForm) -> SiteTag {
    let mask = region::logic_diff(orig, repl);
    SiteTag {
        start: start.into(),
        mask,
        minimal: region::logic_is_minimal(orig, mask),
    }
}

impl<'a> Collector<'a> {
    fn line_of(&self, range: TextRange) -> u32 {
        let start: usize = range.start().into();
        // Number of line-starts at or before `start` == 1-based line number.
        // `partition_point` returns the count of entries `<= start`.
        self.line_starts.partition_point(|&off| off <= start) as u32
    }

    fn push(&mut self, op: Operator, range: TextRange, replacement: &str) {
        self.push_site(op, range, replacement, None);
    }

    /// [`push`](Self::push) with a region-model tag (see [`SiteTag`]).
    fn push_site(
        &mut self,
        op: Operator,
        range: TextRange,
        replacement: &str,
        site: Option<SiteTag>,
    ) {
        let line = self.line_of(range);
        if self.ignores.is_ignored(line, op) {
            return;
        }
        // `annotation_ranges` holds the `|` and `None`-arm tokens of union
        // annotations, whose generic mutation raises at def-time (`str & None` /
        // `str | ""`). Suppress any operator landing inside one; the dedicated
        // type-annotation operators are exempt (they emit the valid union drop).
        // Ranges are token-precise, so `Literal[N]` / `Annotated[..]` values —
        // even inside the same union — still mutate.
        let is_annotation_op = matches!(
            op,
            Operator::NumericTypeSwap | Operator::OptionalTypeDrop | Operator::ContainerTypeSwap
        );
        if !is_annotation_op
            && self
                .annotation_ranges
                .iter()
                .any(|a| a.contains_range(range))
        {
            return;
        }
        let original = &self.source[range];
        // Identity mutant (e.g. `except Exception` -> `Exception`) is
        // unkillable noise; drop it for every operator.
        if original == replacement {
            return;
        }
        // A splice must not fuse word chars into one token: `if~x` ->
        // `ifnot (~x)`, `return~x` -> `returnNone`, `if~x` -> `ifx`.
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let before = self.source[..usize::from(range.start())]
            .chars()
            .next_back();
        let after = self.source[usize::from(range.end())..].chars().next();
        let pad_l = before.is_some_and(is_word)
            && replacement.chars().next().or(after).is_some_and(is_word);
        let pad_r = after.is_some_and(is_word) && replacement.ends_with(is_word);
        let replacement = &format!(
            "{}{replacement}{}",
            if pad_l { " " } else { "" },
            if pad_r { " " } else { "" }
        );
        // Operator is part of the id because two distinct operators can
        // legitimately propose the same (range, original, replacement)
        // tuple — e.g. NumberShift and NumberToZero both emit `1->0` on a
        // literal `1`. Without the operator tag they'd share an id, the
        // cache would conflate their outcomes, and a `filter --ops` run
        // would silently flip verdicts depending on which mutant landed
        // first in iteration order.
        let id = format!(
            "{}@{}:{}:{}->{}",
            self.file.display(),
            u32::from(range.start()),
            op.name(),
            original,
            replacement
        );
        self.out.push(Mutant {
            id,
            file: self.file.clone(),
            operator: op,
            range,
            original: original.to_string(),
            replacement: replacement.to_string(),
            line,
            // Every mutant is emitted while visiting a statement, so this is
            // set; fall back to `line` rather than fabricate a head line.
            stmt_line: if self.stmt_line == 0 {
                line
            } else {
                self.stmt_line
            },
            body_line: self.body_line,
            key: String::new(),
            site,
        });
    }

    /// Expand `inner` to include one adjacent comma (and any whitespace around
    /// it) so dropping a list element doesn't leave a stray `, ,`. Scans
    /// backwards first; falls back to forwards. Returns the extended range,
    /// bounded by `outer`.
    /// `expr`'s range widened over any parentheses wrapping it inside `parent`.
    /// AST ranges exclude them, so dropping `(x)` by its bare range leaves `()`.
    fn paren_range(&self, expr: &Expr, parent: AnyNodeRef) -> TextRange {
        parenthesized_range(expr.into(), parent, self.tokens).unwrap_or(expr.range())
    }

    fn extend_to_consume_comma(&self, inner: TextRange, outer: TextRange) -> TextRange {
        let bytes = self.source.as_bytes();
        let inner_start: usize = inner.start().into();
        let inner_end: usize = inner.end().into();
        let outer_start: usize = outer.start().into();
        let outer_end: usize = outer.end().into();

        let mut i = inner_start;
        while i > outer_start {
            i -= 1;
            let b = bytes[i];
            if b == b',' {
                return TextRange::new((i as u32).into(), (inner_end as u32).into());
            }
            if !b.is_ascii_whitespace() {
                break;
            }
        }
        let mut j = inner_end;
        while j < outer_end {
            let b = bytes[j];
            if b == b',' {
                j += 1;
                while j < outer_end && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                return TextRange::new((inner_start as u32).into(), (j as u32).into());
            }
            if !b.is_ascii_whitespace() {
                break;
            }
            j += 1;
        }
        inner
    }

    /// Locate the operator token `lexeme` in the gap between two operands
    /// (`lhs_end`..`rhs_start`). Searching the gap rather than the whole node
    /// matters: a node-wide `find` hits the first textual match anywhere,
    /// including inside the left operand — `f(a + 1) + b` resolved the outer
    /// `+` to the inner one (a duplicate mutant, outer site never mutated) and
    /// `brand and y` resolved `and` to the letters inside `brand` (a junk
    /// NameError mutant). The gap holds only trivia (whitespace, parens,
    /// line continuations, comments) and the operator itself, so skip trivia
    /// and require the first real token to be `lexeme`.
    fn op_range_between(
        &self,
        lhs_end: TextSize,
        rhs_start: TextSize,
        lexeme: &str,
    ) -> Option<TextRange> {
        let start: usize = lhs_end.into();
        let end: usize = rhs_start.into();
        let gap = &self.source[start..end];
        let bytes = gap.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | b'\\' | b'(' | b')' => i += 1,
                b'#' => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                _ => break,
            }
        }
        let rest = &gap[i..];
        if !rest.starts_with(lexeme) {
            return None;
        }
        // A keyword lexeme (`and`, `in`, `is not`) must end on a word
        // boundary; symbol lexemes are already disambiguated because the gap
        // holds exactly one operator token.
        let ends_word = lexeme
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphabetic);
        if ends_word
            && rest[lexeme.len()..]
                .bytes()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return None;
        }
        let abs_start = start + i;
        Some(TextRange::new(
            (abs_start as u32).into(),
            ((abs_start + lexeme.len()) as u32).into(),
        ))
    }

    fn handle_aug_assign(&mut self, a: &ast::StmtAugAssign) {
        let lex = augop_lexeme(a.op);
        if let Some(r) = self.op_range_between(a.target.range().end(), a.value.range().start(), lex)
        {
            for (orig, repl) in AUG_ASSIGN_SWAPS {
                if *orig == lex {
                    self.push(Operator::AugAssignSwap, r, repl);
                }
            }
        }
    }

    fn handle_return(&mut self, r: &ast::StmtReturn) {
        if let Some(value) = &r.value {
            if !matches!(value.as_ref(), Expr::NoneLiteral(_)) {
                self.push(Operator::ReturnValueToNone, value.range(), "None");
            }
        }
    }

    fn handle_not_insertion(&mut self, range: TextRange) {
        let orig = &self.source[range];
        let repl = format!("not ({})", orig);
        self.push(Operator::NotInsertion, range, &repl);
    }

    fn handle_decorators(&mut self, decs: &[ast::Decorator]) {
        let bytes = self.source.as_bytes();
        for d in decs {
            let r_start: usize = d.range().start().into();
            let r_end: usize = d.range().end().into();
            let mut s = r_start;
            while s > 0 && bytes[s - 1] != b'\n' {
                s -= 1;
            }
            let mut e = r_end;
            while e < bytes.len() && bytes[e] != b'\n' {
                e += 1;
            }
            if e < bytes.len() {
                e += 1;
            }
            let range = TextRange::new((s as u32).into(), (e as u32).into());
            self.push(Operator::RemoveDecorator, range, "");
        }
    }

    fn handle_try(&mut self, t: &ast::StmtTry) {
        for handler in &t.handlers {
            let ast::ExceptHandler::ExceptHandler(h) = handler;
            if let Some(type_) = &h.type_ {
                self.push(Operator::ExceptionClassSwap, type_.range(), "Exception");
                if h.name.is_none() {
                    self.push(Operator::BareExcept, type_.range(), "");
                }
            }
        }
    }

    /// Range covering a leading `async` keyword plus the whitespace up to the
    /// following keyword (`for` / `with`), so replacing it with `""` turns an
    /// `async for` / `async with` into its sync form. `None` when the statement
    /// doesn't actually start with `async` (defensive — `is_async` should have
    /// gated the call). The statement range starts at the `async` token.
    fn async_kw_range(&self, stmt_range: TextRange) -> Option<TextRange> {
        let s: usize = stmt_range.start().into();
        if !self.source[s..].starts_with("async") {
            return None;
        }
        let bytes = self.source.as_bytes();
        let mut e = s + "async".len();
        while e < bytes.len() && bytes[e].is_ascii_whitespace() {
            e += 1;
        }
        Some(TextRange::new((s as u32).into(), (e as u32).into()))
    }

    fn handle_match(&mut self, m: &ast::StmtMatch) {
        // Negate each `case ... if <guard>` guard. A guard decides whether the
        // arm fires; wrapping it in `not (...)` flips which case handles the
        // subject — observable whenever a test depends on the branch taken.
        for case in &m.cases {
            if let Some(guard) = &case.guard {
                let r = guard.range();
                let repl = format!("not ({})", &self.source[r]);
                self.push(Operator::MatchGuardNegate, r, &repl);
            }
        }
    }

    fn handle_raise(&mut self, r: &ast::StmtRaise) {
        // `raise X from <cause>` → `raise X`: drop the explicit exception
        // chaining. Catches tests that assert on the exception type but never
        // on `__cause__`. Covers `from None` too (suppressed chaining).
        if let (Some(exc), Some(cause)) = (&r.exc, &r.cause) {
            let range = TextRange::new(exc.range().end(), cause.range().end());
            self.push(Operator::RaiseFromDrop, range, "");
        }
    }

    fn handle_for(&mut self, f: &ast::StmtFor) {
        let r = f.iter.range();
        self.push(Operator::ZeroIterationForLoop, r, "[]");
        let orig = &self.source[r];
        let one = format!("[next(iter({}))]", orig);
        self.push(Operator::OneIterationForLoop, r, &one);
    }

    /// Emit type-annotation mutations over every annotation attached to a
    /// function (each parameter + the return).
    fn handle_param_annotations(&mut self, params: &ast::Parameters, returns: Option<&Expr>) {
        for p in params
            .posonlyargs
            .iter()
            .chain(params.args.iter())
            .chain(params.kwonlyargs.iter())
        {
            if let Some(a) = &p.parameter.annotation {
                self.annotate(a);
            }
        }
        if let Some(p) = &params.vararg {
            if let Some(a) = &p.annotation {
                self.annotate(a);
            }
        }
        if let Some(p) = &params.kwarg {
            if let Some(a) = &p.annotation {
                self.annotate(a);
            }
        }
        if let Some(r) = returns {
            self.annotate(r);
        }
    }

    /// Recurse a type-annotation expression, emitting the three experimental
    /// type-annotation operators at every level:
    /// - `NumericTypeSwap`: `int` ↔ `float` (bare name).
    /// - `ContainerTypeSwap`: builtin container name swap (`list` → `tuple`, …),
    ///   whether bare (`x: list`) or subscripted (`x: list[int]`).
    /// - `OptionalTypeDrop`: `Optional[T]` → `T` and `T | None` → `T`.
    ///
    /// Recurses into subscript slices and `|` unions so nested annotations
    /// (`dict[str, Optional[int]]`) are covered at each layer.
    fn annotate(&mut self, ann: &Expr) {
        match ann {
            Expr::Name(_) => {
                let r = ann.range();
                let lex = &self.source[r];
                match lex {
                    "int" => self.push(Operator::NumericTypeSwap, r, "float"),
                    "float" => self.push(Operator::NumericTypeSwap, r, "int"),
                    _ => {}
                }
                for (orig, repl) in CONTAINER_TYPE_SWAPS {
                    if *orig == lex {
                        self.push(Operator::ContainerTypeSwap, r, repl);
                    }
                }
            }
            Expr::Subscript(s) => {
                // `Optional[T]` → `T`, bare (`Optional`) or qualified
                // (`typing.Optional`, `t.Optional`) — replace the whole
                // subscript with the inner type's source text.
                let is_optional = match s.value.as_ref() {
                    Expr::Name(_) => &self.source[s.value.range()] == "Optional",
                    Expr::Attribute(a) => a.attr.as_str() == "Optional",
                    _ => false,
                };
                if is_optional {
                    let inner = &self.source[s.slice.range()];
                    self.push(Operator::OptionalTypeDrop, s.range(), inner);
                }
                // Container swaps only for bare builtin names — a `typing.`
                // qualifier is not a subscriptable builtin container.
                if let Expr::Name(_) = s.value.as_ref() {
                    let nr = s.value.range();
                    let name = &self.source[nr];
                    for (orig, repl) in CONTAINER_TYPE_SWAPS {
                        if *orig == name {
                            self.push(Operator::ContainerTypeSwap, nr, repl);
                        }
                    }
                }
                // The slice carries the parameter types (`T`, or a tuple of
                // them) — recurse so nested annotations mutate too.
                self.annotate(&s.slice);
            }
            // `dict[str, int]`'s slice is a tuple of the type args.
            Expr::Tuple(t) => {
                for elt in &t.elts {
                    self.annotate(elt);
                }
            }
            // PEP 604 unions: `T | None` → `T` (drop the optional arm).
            Expr::BinOp(b) if matches!(b.op, ast::Operator::BitOr) => {
                // Suppress exactly the two def-time-invalid generic mutations a
                // union annotation attracts, and nothing else: the arith swap on
                // *this* `|`, and none-to-value on a `None` arm (`str | None` →
                // `str & None` / `str | ""`, both raise at def-time). Scoped to
                // just those tokens — a `Literal[N]` / `Annotated[...]` arm keeps
                // mutating. Per-node op lookup handles nested unions correctly.
                let ls: usize = b.left.range().end().into();
                let rs: usize = b.right.range().start().into();
                if let Some(idx) = self.source[ls..rs].find('|') {
                    let a = ls + idx;
                    self.annotation_ranges
                        .push(TextRange::new((a as u32).into(), ((a + 1) as u32).into()));
                }
                if matches!(b.right.as_ref(), Expr::NoneLiteral(_)) {
                    self.annotation_ranges.push(b.right.range());
                    let keep = &self.source[b.left.range()];
                    self.push(Operator::OptionalTypeDrop, b.range(), keep);
                } else if matches!(b.left.as_ref(), Expr::NoneLiteral(_)) {
                    self.annotation_ranges.push(b.left.range());
                    let keep = &self.source[b.right.range()];
                    self.push(Operator::OptionalTypeDrop, b.range(), keep);
                }
                self.annotate(&b.left);
                self.annotate(&b.right);
            }
            _ => {}
        }
    }

    fn handle_param_defaults(&mut self, params: &ast::Parameters) {
        let all = params
            .posonlyargs
            .iter()
            .chain(params.args.iter())
            .chain(params.kwonlyargs.iter());
        for param in all {
            if let Some(default) = &param.default {
                if !matches!(default.as_ref(), Expr::NoneLiteral(_)) {
                    self.push(Operator::DefaultArgToNone, default.range(), "None");
                }
            }
        }
    }

    // --- per-expression emit helpers -------------------------------------
    // One helper per `Expr::` variant handled by `visit_expr`. Each owns the
    // mutation logic for its node; `visit_expr` is a thin dispatcher that
    // matches the variant (with its guard) and delegates here.

    fn emit_binop(&mut self, b: &ast::ExprBinOp) {
        let lex = binop_lexeme(b.op);
        if let Some(r) = self.op_range_between(b.left.range().end(), b.right.range().start(), lex) {
            for (orig, repl) in ARITH_SWAPS {
                if *orig == lex {
                    self.push(Operator::ArithOpSwap, r, repl);
                }
            }
        }
    }

    fn emit_boolop(&mut self, b: &ast::ExprBoolOp) {
        let is_and = matches!(b.op, ast::BoolOp::And);
        let lex = if is_and { "and" } else { "or" };
        let (orig, swapped) = if is_and {
            (LogicForm::And, LogicForm::Or)
        } else {
            (LogicForm::Or, LogicForm::And)
        };
        let in_truth = self.truth_positions.contains(&b.range());
        if in_truth {
            // `a and b` used as a truth value: its operands are too.
            for v in &b.values {
                self.truth_positions.insert(v.range());
            }
        }
        // The region model covers only a 2-operand connective whose value is
        // used for its truth: elsewhere `a and b` → `a` changes the value, not
        // just its truth, and a longer chain has more than 4 regions.
        let modelled = in_truth && b.values.len() == 2;
        let start = b.range().start();
        // ruff flattens `a and b and c` into one node with three values, so
        // there is one operator site per adjacent pair, not one per node.
        for pair in b.values.windows(2) {
            let Some(r) =
                self.op_range_between(pair[0].range().end(), pair[1].range().start(), lex)
            else {
                continue;
            };
            for (o, repl) in BOOL_SWAPS {
                if *o == lex {
                    let tag = modelled.then(|| logic_tag(start, orig, swapped));
                    self.push_site(Operator::BoolOpSwap, r, repl, tag);
                }
            }
        }
        if !modelled {
            return;
        }
        // Operand drops replace the whole node with one operand, wrapped in
        // parens so a lower-precedence operand (`x if c else y`, a lambda,
        // a walrus) can't re-associate with the surrounding expression.
        let lhs = format!("({})", &self.source[b.values[0].range()]);
        let rhs = format!("({})", &self.source[b.values[1].range()]);
        let node = b.range();
        self.push_site(
            Operator::BoolOperandDrop,
            node,
            &lhs,
            Some(logic_tag(start, orig, LogicForm::Lhs)),
        );
        // `a and a`: both drops are the same edit.
        if rhs != lhs {
            self.push_site(
                Operator::BoolOperandDrop,
                node,
                &rhs,
                Some(logic_tag(start, orig, LogicForm::Rhs)),
            );
        }
        let (konst, kform, rest, rform) = if is_and {
            ("False", LogicForm::False, "True", LogicForm::True)
        } else {
            ("True", LogicForm::True, "False", LogicForm::False)
        };
        self.push_site(
            Operator::BoolOpToConst,
            node,
            konst,
            Some(logic_tag(start, orig, kform)),
        );
        self.push_site(
            Operator::RegionRest,
            node,
            rest,
            Some(logic_tag(start, orig, rform)),
        );
    }

    fn emit_unaryop(&mut self, u: &ast::ExprUnaryOp) {
        use ast::UnaryOp::*;
        let start = u.range().start();
        match u.op {
            USub | UAdd => {
                let end = TextSize::from(u32::from(start) + 1);
                let r = TextRange::new(start, end);
                let lex = &self.source[r];
                let repl = if lex == "-" { "+" } else { "-" };
                self.push(Operator::UnaryOpSwap, r, repl);
            }
            Not => {
                // Not up to the operand: a parenthesized operand's range
                // excludes its `(`, so `not (a)` would lose the open paren.
                let kw = &self.source[usize::from(start) + 3..];
                let ws = kw.len() - kw.trim_start_matches([' ', '\t']).len();
                let r = TextRange::at(start, TextSize::from(3 + ws as u32));
                self.push(Operator::UnaryOpSwap, r, "");
            }
            Invert => {
                let end = TextSize::from(u32::from(start) + 1);
                let r = TextRange::new(start, end);
                self.push(Operator::UnaryOpSwap, r, "");
            }
        }
    }

    fn emit_compare(&mut self, c: &ast::ExprCompare) {
        // The region model covers a single ordering op only: in a chain
        // `a < b < c` one op's regions aren't the whole predicate's.
        let modelled = c.ops.len() == 1 && region::is_ordering(cmpop_lexeme(c.ops[0]));
        let start = c.range().start();
        for (i, op) in c.ops.iter().enumerate() {
            if matches!(op, ast::CmpOp::Is | ast::CmpOp::IsNot) {
                self.identity_operands
                    .extend([c.operands[i].range(), c.operands[i + 1].range()]);
            }
            let lex = cmpop_lexeme(*op);
            let tag = |repl: &str| {
                if modelled {
                    ror_tag(start, lex, repl)
                } else {
                    None
                }
            };
            let lhs_end = c.operands[i].range().end();
            let Some(r) = self.op_range_between(lhs_end, c.operands[i + 1].range().start(), lex)
            else {
                continue;
            };
            let mut emitted: Vec<&str> = Vec::new();
            for (orig, repl) in COMPARE_SWAPS {
                if *orig == lex {
                    self.push_site(Operator::CompareOpSwap, r, repl, tag(repl));
                    emitted.push(repl);
                }
            }
            for (orig, repl) in BOUNDARY_SWAPS {
                if *orig == lex {
                    self.push_site(Operator::BoundaryShift, r, repl, tag(repl));
                    emitted.push(repl);
                }
            }
            if !modelled {
                continue;
            }
            // The two dominators the default set lacks (see `region`): the
            // equality op that differs only off the boundary, and the constant
            // that differs only on the original's true side.
            let strict = matches!(lex, "<" | ">");
            let (eq, konst) = if strict {
                ("!=", "False")
            } else {
                ("==", "True")
            };
            self.push_site(Operator::RelationalToEquality, r, eq, tag(eq));
            self.push_site(Operator::CompareToConst, c.range(), konst, tag(konst));
            emitted.extend([eq, konst]);
            // Whatever is left of the 7 forms, for the subsumption gate.
            for f in region::ror_candidates(lex) {
                if emitted.contains(&f) {
                    continue;
                }
                let range = if matches!(f, "True" | "False") {
                    c.range()
                } else {
                    r
                };
                self.push_site(Operator::RegionRest, range, f, tag(f));
            }
        }
    }

    /// Emit the four integer mutants (±1 shift, to-zero, negate) for a parsed
    /// value `v` at range `r`, formatting each in the literal's original `radix`.
    /// Shared by the `i64` and wider-`i128` parse paths in [`emit_number`]. `v`
    /// is always ≥ 0 here (the lexeme carries no sign), so `-v` can't overflow.
    fn push_int_mutants(&mut self, r: TextRange, v: i128, radix: u32) {
        self.push(
            Operator::NumberShift,
            r,
            &format_int(v.wrapping_add(1), radix),
        );
        self.push(
            Operator::NumberShift,
            r,
            &format_int(v.wrapping_sub(1), radix),
        );
        if v != 0 {
            self.push(Operator::NumberToZero, r, "0");
            self.push(Operator::NumberToNeg, r, &format_int(-v, radix));
        }
    }

    fn emit_number(&mut self, n: &ast::ExprNumberLiteral) {
        let r = n.range();
        let lex = &self.source[r];
        // Imaginary literals (`1j`, `2.5J`) are complex; shifting to a real
        // literal would change the type. Leave them alone.
        if lex.ends_with('j') || lex.ends_with('J') {
            return;
        }
        // Python allows `_` digit separators (`1_000`) that Rust's parsers
        // reject; strip them before parsing.
        let cleaned = lex.replace('_', "");
        if let Some((digits, radix)) = split_radix(&cleaned) {
            // Integer literal (decimal or `0x`/`0o`/`0b`-prefixed). Preserve the
            // original base in the replacement so the mutant reads naturally.
            // Try `i64` first, then fall through to `i128` for literals above
            // `i64::MAX` (e.g. `99999999999999999999`) — Python ints are
            // unbounded, so without the wider fallback those overflow
            // `i64::from_str_radix`, push nothing, and never reach the float
            // branch below, leaving the literal silently un-mutated. (Beyond
            // `i128` — ~39+ digit literals — still needs bignum and is left
            // alone.)
            if let Ok(v) = i64::from_str_radix(digits, radix) {
                self.push_int_mutants(r, i128::from(v), radix);
            } else if let Ok(v) = i128::from_str_radix(digits, radix) {
                self.push_int_mutants(r, v, radix);
            }
        } else if let Ok(v) = cleaned.parse::<f64>() {
            // Float literal (incl. exponent form like `1e3`). `format_float`
            // keeps the result a float so `5.0` shifts to `6.0`, not `6`.
            if v.is_finite() {
                // Past f64 integer precision (|v| ≳ 2^53, e.g. `1e16`) adding or
                // subtracting 1.0 is a no-op: `v + 1.0 == v`. Emitting such a
                // shift produces a value-identical mutant no test can ever kill —
                // a guaranteed false Survived that deflates the mutation score
                // (default runs have neither `--tce` nor `--equiv-detect` to
                // catch it). Only push a shift that actually changes the value.
                if v + 1.0 != v {
                    self.push(Operator::NumberShift, r, &format_float(v + 1.0));
                }
                if v - 1.0 != v {
                    self.push(Operator::NumberShift, r, &format_float(v - 1.0));
                }
                if v != 0.0 {
                    self.push(Operator::NumberToZero, r, "0");
                    self.push(Operator::NumberToNeg, r, &format_float(-v));
                }
            }
        }
    }

    fn emit_string(&mut self, s: &ast::ExprStringLiteral) {
        let r = s.range();
        let lex = &self.source[r];
        for (orig, repl) in CONSTANT_SWAPS {
            if *orig == lex {
                self.push(Operator::ConstantReplace, r, repl);
            }
        }
        if !is_empty_string_literal(lex) {
            self.push(Operator::StringToEmpty, r, "\"\"");
            if let Some(s) = wrap_with_sentinel(lex) {
                self.push(Operator::StringSentinel, r, &s);
            }
            // Parity (opt-in): UPPER/lower-case the literal content,
            // mirroring mutmut's string-case mutation.
            if let Some(s) = swap_string_case(lex, true) {
                self.push(Operator::StringCaseSwap, r, &s);
            }
            if let Some(s) = swap_string_case(lex, false) {
                self.push(Operator::StringCaseSwap, r, &s);
            }
        }
    }

    fn emit_bytes(&mut self, b: &ast::ExprBytesLiteral) {
        let r = b.range();
        let lex = &self.source[r];
        if !is_empty_bytes_literal(lex) {
            if let Some(s) = wrap_with_sentinel(lex) {
                self.push(Operator::BytesSentinel, r, &s);
            }
        }
    }

    fn emit_boolean(&mut self, b: &ast::ExprBooleanLiteral) {
        let r = b.range();
        let lex = &self.source[r];
        for (orig, repl) in CONSTANT_SWAPS {
            if *orig == lex {
                self.push(Operator::ConstantReplace, r, repl);
            }
        }
    }

    fn emit_await(&mut self, a: &ast::ExprAwait) {
        // `await X` → `X`: drop the await. The expression now evaluates
        // to the coroutine/awaitable itself instead of its result —
        // observable wherever the awaited value is used (comparison,
        // attribute access, return). Range covers `await ` up to the
        // operand start.
        let r = TextRange::new(a.range().start(), a.value.range().start());
        self.push(Operator::AwaitDrop, r, "");
    }

    fn emit_call(&mut self, c: &ast::ExprCall) {
        // Parity: whole call result → None (does the return value
        // matter where it's used?).
        self.push(Operator::ExprToNone, c.range(), "None");
        for kw in &*c.arguments.keywords {
            // Skip `**kwargs` splats (kw.arg is None).
            if kw.arg.is_none() {
                continue;
            }
            let r = self.extend_to_consume_comma(kw.range(), c.arguments.range());
            self.push(Operator::KeywordArgDrop, r, "");
            // arg-to-none: does the callee actually use this keyword's
            // value? Skip values already `None` (no-op).
            if !matches!(kw.value, Expr::NoneLiteral(_)) {
                self.push(Operator::ArgToNone, kw.value.range(), "None");
            }
        }
        for arg in &*c.arguments.args {
            // `getLogger(__name__)` → `getLogger(None)` / `getLogger()` both
            // yield a working (root) logger: equivalent, no test can see it.
            if is_logger_name_arg(&c.func, arg) {
                continue;
            }
            // Parity: drop the positional argument entirely.
            let ar = self.paren_range(arg, (&c.arguments).into());
            let dr = self.extend_to_consume_comma(ar, c.arguments.range());
            self.push(Operator::PositionalDrop, dr, "");
            // Skip `*args` splats — `f(None)` would drop the unpack
            // semantics — and values already `None`.
            if matches!(arg, Expr::Starred(_) | Expr::NoneLiteral(_)) {
                continue;
            }
            self.push(Operator::ArgToNone, arg.range(), "None");
        }
    }

    /// Drop each element of a list/set/tuple literal in turn (PositionalDrop).
    /// Shared by `Expr::List`/`Set`/`Tuple`, which differ only in node type.
    fn emit_seq_drop(&mut self, elts: &[Expr], container: AnyNodeRef) {
        let tuple = matches!(container, AnyNodeRef::ExprTuple(_));
        for (i, elt) in elts.iter().enumerate() {
            // `(a, *b)` → `(*b)` / `x = *b` is a syntax error: a tuple can't
            // shrink to a lone starred element. Lists and sets can.
            if tuple && elts.len() == 2 && elts[1 - i].is_starred_expr() {
                continue;
            }
            let er = self.paren_range(elt, container);
            let r = self.extend_to_consume_comma(er, container.range());
            self.push(Operator::PositionalDrop, r, "");
        }
    }

    fn emit_dict(&mut self, d: &ast::ExprDict) {
        for item in &d.items {
            // Skip `**spread` items where key is None.
            let key = match &item.key {
                Some(k) => k,
                None => continue,
            };
            let item_range = TextRange::new(
                self.paren_range(key, d.into()).start(),
                self.paren_range(&item.value, d.into()).end(),
            );
            let r = self.extend_to_consume_comma(item_range, d.range());
            self.push(Operator::DictItemDrop, r, "");
        }
    }

    /// Record the children of `stmt` that are used only for their truth. Runs
    /// before the walk descends, so the child sees its own entry.
    fn mark_truth_positions_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::If(s) => {
                self.truth_positions.insert(s.test.range());
                for clause in &s.elif_else_clauses {
                    if let Some(test) = &clause.test {
                        self.truth_positions.insert(test.range());
                    }
                }
            }
            Stmt::While(s) => {
                self.truth_positions.insert(s.test.range());
            }
            Stmt::Assert(s) => {
                self.truth_positions.insert(s.test.range());
            }
            Stmt::Match(m) => {
                for case in &m.cases {
                    if let Some(guard) = &case.guard {
                        self.truth_positions.insert(guard.range());
                    }
                }
            }
            _ => {}
        }
    }

    /// Expression counterpart of [`mark_truth_positions_stmt`]. `BoolOp`
    /// operands are marked in `emit_boolop`, which knows whether the node
    /// itself is in truth position.
    ///
    /// [`mark_truth_positions_stmt`]: Self::mark_truth_positions_stmt
    fn mark_truth_positions_expr(&mut self, expr: &Expr) {
        let generators: &[ast::Comprehension] = match expr {
            Expr::If(i) => {
                self.truth_positions.insert(i.test.range());
                return;
            }
            Expr::UnaryOp(u) if matches!(u.op, ast::UnaryOp::Not) => {
                self.truth_positions.insert(u.operand.range());
                return;
            }
            Expr::ListComp(c) => &c.generators,
            Expr::SetComp(c) => &c.generators,
            Expr::DictComp(c) => &c.generators,
            Expr::Generator(c) => &c.generators,
            _ => return,
        };
        for g in generators {
            for cond in &g.ifs {
                self.truth_positions.insert(cond.range());
            }
        }
    }

    fn emit_slice(&mut self, s: &ast::ExprSlice) {
        if let Some(lower) = &s.lower {
            self.push(Operator::SliceBoundDrop, lower.range(), "");
        }
        if let Some(upper) = &s.upper {
            self.push(Operator::SliceBoundDrop, upper.range(), "");
        }
        if let Some(step) = &s.step {
            let r = step.range();
            let lex = &self.source[r];
            let repl = if lex == "1" { "2" } else { "1" };
            self.push(Operator::SliceStepMutate, r, repl);
        }
    }
}

impl<'ast, 'a> SourceOrderVisitor<'ast> for Collector<'a> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if is_bare_literal_stmt(stmt) {
            return;
        }
        // Innermost enclosing statement wins, and is restored on the way out,
        // so a nested body's mutants do not inherit the outer statement's head.
        let outer_stmt_line = self.stmt_line;
        let outer_body_line = std::mem::take(&mut self.body_line);
        self.stmt_line = self.line_of(stmt.range());
        self.mark_truth_positions_stmt(stmt);
        match stmt {
            Stmt::AugAssign(a) => self.handle_aug_assign(a),
            Stmt::Return(r) => self.handle_return(r),
            Stmt::Break(b) => self.push(Operator::BreakContinueSwap, b.range, "continue"),
            Stmt::Continue(c) => self.push(Operator::BreakContinueSwap, c.range, "break"),
            Stmt::If(s) => self.handle_not_insertion(s.test.range()),
            Stmt::While(s) => self.handle_not_insertion(s.test.range()),
            Stmt::Assert(s) => self.handle_not_insertion(s.test.range()),
            Stmt::FunctionDef(f) => {
                // Header mutants (here and in the walk below, before the body's
                // own statements reset it) take their tests from the body.
                self.body_line = f
                    .body
                    .iter()
                    .find(|s| !is_bare_literal_stmt(s))
                    .map_or(0, |s| self.line_of(s.range()));
                self.handle_decorators(&f.decorator_list);
                self.handle_param_defaults(&f.parameters);
                self.handle_param_annotations(&f.parameters, f.returns.as_deref());
            }
            Stmt::ClassDef(c) => {
                self.handle_decorators(&c.decorator_list);
            }
            Stmt::Try(t) => self.handle_try(t),
            Stmt::For(f) => {
                if f.is_async {
                    // `async for` → `for`: sync iteration over an async iterator
                    // raises at runtime — a reliable kill wherever it runs. Skip
                    // the loop-count mutants here: `[]` / `[next(iter(...))]` are
                    // not async-iterable, so on an `async for` they raise the
                    // same TypeError instead of producing an empty/one-shot loop
                    // — redundant with async-for-to-sync and invalid by
                    // construction.
                    if let Some(r) = self.async_kw_range(f.range()) {
                        self.push(Operator::AsyncForToSync, r, "");
                    }
                } else {
                    self.handle_for(f);
                }
            }
            Stmt::With(w) if w.is_async => {
                // `async with` → `with`: a sync context-manager protocol on an
                // async CM raises at runtime.
                if let Some(r) = self.async_kw_range(w.range()) {
                    self.push(Operator::AsyncWithToSync, r, "");
                }
            }
            Stmt::Match(m) => self.handle_match(m),
            Stmt::Raise(r) => self.handle_raise(r),
            // Variable annotation (`x: int = 0`): mutate the annotation only;
            // the value (if any) is handled by the generic expr pass.
            Stmt::AnnAssign(a) => self.annotate(&a.annotation),
            Stmt::Assign(a) if !matches!(a.value.as_ref(), Expr::NoneLiteral(_)) => {
                self.push(Operator::AssignValueToNone, a.value.range(), "None");
            }
            _ => {}
        }
        walk_stmt(self, stmt);
        self.stmt_line = outer_stmt_line;
        self.body_line = outer_body_line;
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        self.mark_truth_positions_expr(expr);
        // Thin dispatcher: match the variant (with its guard) and delegate to
        // the matching `emit_*` helper. Bodies live on `Collector` above.
        match expr {
            Expr::BinOp(b) => self.emit_binop(b),
            Expr::BoolOp(b) => self.emit_boolop(b),
            Expr::UnaryOp(u) => self.emit_unaryop(u),
            Expr::Compare(c) => self.emit_compare(c),
            Expr::NumberLiteral(n) => self.emit_number(n),
            Expr::StringLiteral(s) => self.emit_string(s),
            // f-strings (`Expr::FString`) are a distinct node from plain string
            // literals, so the catalogue used to skip them entirely. They carry
            // real logic (error messages, formatted output); collapse the whole
            // f-string to an empty string — does the formatted result matter?
            Expr::FString(_) => {
                self.push(Operator::StringToEmpty, expr.range(), "\"\"");
            }
            Expr::BytesLiteral(b) => self.emit_bytes(b),
            Expr::BooleanLiteral(b) => self.emit_boolean(b),
            Expr::Await(a) => self.emit_await(a),
            Expr::Lambda(l) if !matches!(l.body.as_ref(), Expr::NoneLiteral(_)) => {
                self.push(Operator::LambdaBodyToNone, l.body.range(), "None");
            }
            Expr::NoneLiteral(_) => {
                // Does code distinguish `None` from a value? Replacing it with a
                // non-None sentinel flips `is None` / `or default` / optional
                // logic. `""` mirrors mutmut's None replacement.
                let value = if self.identity_operands.contains(&expr.range()) {
                    "str()"
                } else {
                    "\"\""
                };
                self.push(Operator::NoneToValue, expr.range(), value);
            }
            Expr::Call(c) => self.emit_call(c),
            // Parity: value-position attribute / subscript reads → None. Only
            // Load context (mutating a Store target would be a syntax error).
            Expr::Attribute(a) if matches!(a.ctx, ast::ExprContext::Load) => {
                self.push(Operator::ExprToNone, a.range(), "None");
            }
            Expr::Subscript(s) if matches!(s.ctx, ast::ExprContext::Load) => {
                self.push(Operator::ExprToNone, s.range(), "None");
            }
            // Parity: drop one element from a list/set/tuple literal (≥2 elts,
            // mirroring the dict-item-drop bound).
            Expr::List(l) if l.elts.len() >= 2 => self.emit_seq_drop(&l.elts, l.into()),
            Expr::Set(s) if s.elts.len() >= 2 => self.emit_seq_drop(&s.elts, s.into()),
            // `(a, *d)` minus `a` is a bare `*d` — not valid Python.
            Expr::Tuple(t)
                if t.elts.len() > 2
                    || (t.elts.len() == 2 && !t.elts.iter().any(Expr::is_starred_expr)) =>
            {
                self.emit_seq_drop(&t.elts, t.into())
            }
            Expr::Dict(d) if d.items.len() >= 2 => self.emit_dict(d),
            Expr::Slice(s) => self.emit_slice(s),
            _ => {}
        }
        walk_expr(self, expr);
    }
}

#[cfg(test)]
mod tests;

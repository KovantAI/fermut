//! Operator catalog: every mutation kind fermut knows + lexeme swap tables.
//!
//! [`Operator`] is the enum the visitor emits: the built-in operators, plus
//! [`Operator::Custom`] for a project's own (see `custom`). The `*_SWAPS` tables
//! drive the table-driven operators (arith, compare, boundary, bool, aug-
//! assign, constant) — adding an entry adds a mutation without touching the
//! visitor. Operators outside that pattern (return-to-None, decorator drop,
//! slice bounds, etc.) have bespoke handlers in `visitor.rs`.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// Name of a project's own operator, `custom:` included.
// Interned, so `Operator` stays `Copy`: a process sees few distinct names.
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(inline))]
#[derive(Copy, Clone, Debug, Serialize, PartialEq, Eq, Hash)]
pub struct CustomOp(
    #[cfg_attr(test, schemars(regex(pattern = r"^custom:[a-z0-9-]+$")))] &'static str,
);

impl CustomOp {
    pub const PREFIX: &'static str = "custom:";

    /// `None` unless `name` is `custom:` plus lowercase letters, digits or `-`
    /// (mutant ids use `:` and `->` as separators).
    pub fn new(name: &str) -> Option<Self> {
        static NAMES: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
        let bare = name.strip_prefix(Self::PREFIX)?;
        let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if bare.is_empty() || !bare.bytes().all(valid) {
            return None;
        }
        let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
        let names = names.get_or_insert_with(HashSet::new);
        if let Some(known) = names.get(name) {
            return Some(Self(known));
        }
        let name: &'static str = Box::leak(name.into());
        names.insert(name);
        Some(Self(name))
    }

    /// The name in `custom_ops`, without `custom:`.
    pub fn bare(self) -> &'static str {
        &self.0[Self::PREFIX.len()..]
    }
}

impl<'de> Deserialize<'de> for CustomOp {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        Self::new(&name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown operator `{name}`")))
    }
}

/// Operator name in kebab case, without the `exp:` / `parity:` prefix the
/// mutant id carries. See the operators reference for what each does. One of
/// the project's own operators (`custom_ops`) keeps its `custom:` prefix.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Operator {
    ArithOpSwap,
    CompareOpSwap,
    BoolOpSwap,
    ConstantReplace,
    BoundaryShift,
    AugAssignSwap,
    UnaryOpSwap,
    NumberShift,
    ReturnValueToNone,
    BreakContinueSwap,
    NotInsertion,
    RemoveDecorator,
    DefaultArgToNone,
    LambdaBodyToNone,
    SliceBoundDrop,
    SliceStepMutate,
    AssignValueToNone,
    NumberToZero,
    NumberToNeg,
    StringToEmpty,
    StringSentinel,
    BytesSentinel,
    KeywordArgDrop,
    DictItemDrop,
    ArgToNone,
    NoneToValue,
    AwaitDrop,
    AsyncForToSync,
    AsyncWithToSync,
    MatchGuardNegate,

    // Minimal-profile operators — the region-model dominators the default set
    // lacks (see `region`). Always emitted by the visitor; the `--operators`
    // profile filter keeps them only under `minimal` / `full`.
    // Serialized under their CLI names; the aliases read reports written
    // before the names were unified.
    #[serde(rename = "ror-equality", alias = "relational-to-equality")]
    RelationalToEquality,
    #[serde(rename = "ror-const", alias = "compare-to-const")]
    CompareToConst,
    BoolOperandDrop,
    #[serde(rename = "bool-const", alias = "bool-op-to-const")]
    BoolOpToConst,
    /// The remaining region-model forms of a site, so the subsumption gate can
    /// check all 7 ROR mutants. Kept only under the hidden `ror-all` profile.
    RegionRest,

    // Experimental — opt-in via `--experimental`.
    // Higher noise: more equivalent mutants, more likely to break runtime
    // semantics in ways the test suite can't usefully detect.
    ExceptionClassSwap,
    BareExcept,
    ZeroIterationForLoop,
    OneIterationForLoop,
    RaiseFromDrop,
    // Type-annotation operators. Annotations are rarely enforced at runtime
    // (Python evaluates but does not check them), so most survive — unless the
    // project runtime-validates types (pydantic, dataclasses, beartype), where
    // they light up real gaps. Experimental for that reason.
    NumericTypeSwap,
    OptionalTypeDrop,
    ContainerTypeSwap,

    // Parity — opt-in via `--parity`. Exist to broaden overlap with other
    // mutation tools (mutmut) for cross-tool comparison, NOT for normal
    // scoring. Very high noise: many equivalent/trivial mutants. Off by
    // default; never counted in a default run's score.
    ExprToNone,
    PositionalDrop,
    StringCaseSwap,

    /// One of the project's own (`custom_ops`). Any valid name reads back, so
    /// reports open without the operator's code.
    #[serde(untagged)]
    Custom(CustomOp),
}

impl Operator {
    pub fn name(self) -> &'static str {
        match self {
            Self::ArithOpSwap => "arith-op-swap",
            Self::CompareOpSwap => "compare-op-swap",
            Self::BoolOpSwap => "bool-op-swap",
            Self::ConstantReplace => "constant-replace",
            Self::BoundaryShift => "boundary-shift",
            Self::AugAssignSwap => "aug-assign-swap",
            Self::UnaryOpSwap => "unary-op-swap",
            Self::NumberShift => "number-shift",
            Self::ReturnValueToNone => "return-value-to-none",
            Self::BreakContinueSwap => "break-continue-swap",
            Self::NotInsertion => "not-insertion",
            Self::RemoveDecorator => "remove-decorator",
            Self::DefaultArgToNone => "default-arg-to-none",
            Self::LambdaBodyToNone => "lambda-body-to-none",
            Self::SliceBoundDrop => "slice-bound-drop",
            Self::SliceStepMutate => "slice-step-mutate",
            Self::AssignValueToNone => "assign-value-to-none",
            Self::NumberToZero => "number-to-zero",
            Self::NumberToNeg => "number-to-neg",
            Self::StringToEmpty => "string-to-empty",
            Self::StringSentinel => "string-sentinel",
            Self::BytesSentinel => "bytes-sentinel",
            Self::KeywordArgDrop => "keyword-arg-drop",
            Self::DictItemDrop => "dict-item-drop",
            Self::ArgToNone => "arg-to-none",
            Self::NoneToValue => "none-to-value",
            Self::AwaitDrop => "await-drop",
            Self::AsyncForToSync => "async-for-to-sync",
            Self::AsyncWithToSync => "async-with-to-sync",
            Self::MatchGuardNegate => "match-guard-negate",
            Self::RelationalToEquality => "ror-equality",
            Self::CompareToConst => "ror-const",
            Self::BoolOperandDrop => "bool-operand-drop",
            Self::BoolOpToConst => "bool-const",
            Self::RegionRest => "region-rest",
            Self::ExceptionClassSwap => "exp:exception-class-swap",
            Self::BareExcept => "exp:bare-except",
            Self::ZeroIterationForLoop => "exp:zero-iteration-for-loop",
            Self::OneIterationForLoop => "exp:one-iteration-for-loop",
            Self::RaiseFromDrop => "exp:raise-from-drop",
            Self::NumericTypeSwap => "exp:numeric-type-swap",
            Self::OptionalTypeDrop => "exp:optional-type-drop",
            Self::ContainerTypeSwap => "exp:container-type-swap",
            Self::ExprToNone => "parity:expr-to-none",
            Self::PositionalDrop => "parity:positional-drop",
            Self::StringCaseSwap => "parity:string-case-swap",
            Self::Custom(op) => op.0,
        }
    }

    pub fn is_experimental(self) -> bool {
        matches!(
            self,
            Self::ExceptionClassSwap
                | Self::BareExcept
                | Self::ZeroIterationForLoop
                | Self::OneIterationForLoop
                | Self::RaiseFromDrop
                | Self::NumericTypeSwap
                | Self::OptionalTypeDrop
                | Self::ContainerTypeSwap
        )
    }

    /// Parity operators exist only to broaden overlap with other mutation
    /// tools for comparison. Off unless `--parity`; never in a default score.
    pub fn is_parity(self) -> bool {
        matches!(
            self,
            Self::ExprToNone | Self::PositionalDrop | Self::StringCaseSwap
        )
    }

    /// Emitted only for the `minimal` / `full` operator profiles: the
    /// region-model dominators the default catalogue lacks.
    pub fn is_minimal_only(self) -> bool {
        matches!(
            self,
            Self::RelationalToEquality
                | Self::CompareToConst
                | Self::BoolOperandDrop
                | Self::BoolOpToConst
        )
    }

    /// Gated by the operator profile rather than on by default: the
    /// minimal-only operators plus [`Operator::RegionRest`].
    pub fn is_profile_gated(self) -> bool {
        self.is_minimal_only() || self == Self::RegionRest
    }

    /// The built-in operators.
    pub fn all() -> &'static [Operator] {
        &[
            Operator::ArithOpSwap,
            Operator::CompareOpSwap,
            Operator::BoolOpSwap,
            Operator::ConstantReplace,
            Operator::BoundaryShift,
            Operator::AugAssignSwap,
            Operator::UnaryOpSwap,
            Operator::NumberShift,
            Operator::ReturnValueToNone,
            Operator::BreakContinueSwap,
            Operator::NotInsertion,
            Operator::RemoveDecorator,
            Operator::DefaultArgToNone,
            Operator::LambdaBodyToNone,
            Operator::SliceBoundDrop,
            Operator::SliceStepMutate,
            Operator::AssignValueToNone,
            Operator::NumberToZero,
            Operator::NumberToNeg,
            Operator::StringToEmpty,
            Operator::StringSentinel,
            Operator::BytesSentinel,
            Operator::KeywordArgDrop,
            Operator::DictItemDrop,
            Operator::ArgToNone,
            Operator::NoneToValue,
            Operator::AwaitDrop,
            Operator::AsyncForToSync,
            Operator::AsyncWithToSync,
            Operator::MatchGuardNegate,
            Operator::RelationalToEquality,
            Operator::CompareToConst,
            Operator::BoolOperandDrop,
            Operator::BoolOpToConst,
            Operator::RegionRest,
            Operator::ExceptionClassSwap,
            Operator::BareExcept,
            Operator::ZeroIterationForLoop,
            Operator::OneIterationForLoop,
            Operator::RaiseFromDrop,
            Operator::NumericTypeSwap,
            Operator::OptionalTypeDrop,
            Operator::ContainerTypeSwap,
            Operator::ExprToNone,
            Operator::PositionalDrop,
            Operator::StringCaseSwap,
        ]
    }

    /// Look up an operator by its canonical name. Accepts the bare name with
    /// or without the `exp:` / `parity:` prefix used by gated operators. Any
    /// valid `custom:` name is an operator, configured or not.
    pub fn from_name(s: &str) -> Option<Operator> {
        fn strip(n: &str) -> &str {
            n.strip_prefix("exp:")
                .or_else(|| n.strip_prefix("parity:"))
                .unwrap_or(n)
        }
        let key = strip(s.trim());
        if let Some(op) = CustomOp::new(key) {
            return Some(Self::Custom(op));
        }
        Self::all().iter().copied().find(|o| strip(o.name()) == key)
    }
}

/// Binary-op swaps (arithmetic + bitwise + shift). Uses one operator label.
pub const ARITH_SWAPS: &[(&str, &str)] = &[
    ("+", "-"),
    ("-", "+"),
    ("*", "/"),
    ("/", "*"),
    ("//", "/"),
    ("%", "*"),
    ("**", "*"),
    ("&", "|"),
    ("|", "&"),
    ("^", "&"),
    ("<<", ">>"),
    (">>", "<<"),
];

pub const COMPARE_SWAPS: &[(&str, &str)] = &[
    ("==", "!="),
    ("!=", "=="),
    ("<", ">="),
    (">", "<="),
    ("<", ">"),
    (">", "<"),
    ("<=", ">="),
    (">=", "<="),
    ("is", "is not"),
    ("is not", "is"),
    ("in", "not in"),
    ("not in", "in"),
];

pub const BOUNDARY_SWAPS: &[(&str, &str)] = &[("<", "<="), ("<=", "<"), (">", ">="), (">=", ">")];

pub const BOOL_SWAPS: &[(&str, &str)] = &[("and", "or"), ("or", "and")];

pub const AUG_ASSIGN_SWAPS: &[(&str, &str)] = &[
    ("+=", "-="),
    ("-=", "+="),
    ("*=", "/="),
    ("/=", "*="),
    ("//=", "/="),
    ("%=", "*="),
    ("**=", "*="),
    ("&=", "|="),
    ("|=", "&="),
    ("^=", "&="),
    ("<<=", ">>="),
    (">>=", "<<="),
];

pub const CONSTANT_SWAPS: &[(&str, &str)] =
    &[("True", "False"), ("False", "True"), ("\"\"", "\"fermut\"")];

/// Builtin container-type swaps for annotations (`list[int]` → `tuple[int]`).
/// Restricted to always-in-scope, subscriptable builtins (3.9+) so a swapped
/// annotation never introduces an undefined name — no import assumptions. Used
/// only in annotation position by `ContainerTypeSwap`.
pub const CONTAINER_TYPE_SWAPS: &[(&str, &str)] = &[
    ("list", "tuple"),
    ("tuple", "list"),
    ("set", "frozenset"),
    ("frozenset", "set"),
];

#[expect(clippy::too_many_lines, reason = "one arm per operator")]
pub(crate) fn operator_hint(op: Operator) -> &'static str {
    match op {
        Operator::BoundaryShift => {
            "boundary shift (`>=`↔`>`, `<=`↔`<`). Tests likely cover non-equal cases \
             but miss the exact boundary value. Add a test where the input equals the bound."
        }
        Operator::CompareOpSwap => {
            "comparison flipped. Tests likely assert truthiness, not the specific \
             ordering. Add a case where the swapped comparator would yield a different result."
        }
        Operator::ArithOpSwap => {
            "arithmetic op swapped. Tests likely assert a property (positive, non-empty) \
             rather than the exact numeric result. Pin an exact value."
        }
        Operator::BoolOpSwap => {
            "`and`↔`or` swap. Tests likely cover both-true and both-false; add a case \
             where exactly one operand is true."
        }
        Operator::RelationalToEquality => {
            "ordering compare replaced with `!=`/`==`. The tests never take the side of \
             the bound the original rejects (or never hit the bound). Add a case on the \
             other side of the comparison and assert the result."
        }
        Operator::CompareToConst | Operator::RegionRest => {
            "comparison replaced with a constant. The tests only exercise one outcome \
             of it. Add a case where the comparison goes the other way."
        }
        Operator::BoolOperandDrop => {
            "`and`/`or` replaced with one operand. The dropped operand never decides \
             the outcome in the tests. Add a case where only that operand changes the \
             result."
        }
        Operator::BoolOpToConst => {
            "`and`/`or` replaced with a constant. The tests never take the branch where \
             the condition goes the other way. Add a case for it."
        }
        Operator::NotInsertion => {
            "extra `not` survived. Tests likely don't check the negative path. Add a \
             test that exercises the false branch."
        }
        Operator::ReturnValueToNone => {
            "return value replaced with `None`. Tests likely call the function for \
             side effects without asserting the return value."
        }
        Operator::AssignValueToNone => {
            "assignment replaced with `None`. Tests likely never read this attribute/\
             local in a way that would distinguish `None` from the real value."
        }
        Operator::ConstantReplace => {
            "constant tweaked. Tests likely don't assert the exact constant; add an \
             equality assertion against a known expected value."
        }
        Operator::NumberShift | Operator::NumberToZero | Operator::NumberToNeg => {
            "numeric value mutated. Tests likely tolerate a range; assert on the exact \
             expected value."
        }
        Operator::StringToEmpty | Operator::StringSentinel => {
            "string replaced. Tests likely check truthiness only; assert the exact string."
        }
        Operator::BytesSentinel => {
            "bytes replaced. Tests likely check length/truthiness; assert the exact bytes."
        }
        Operator::AugAssignSwap => {
            "augmented assignment swapped (`+=`↔`-=`, ...). Tests likely don't observe \
             the accumulator value over multiple iterations."
        }
        Operator::UnaryOpSwap => {
            "unary op flipped (`-`↔`+`, `not`↔identity). Add a test with a non-zero \
             input that distinguishes sign."
        }
        Operator::BreakContinueSwap => {
            "`break`↔`continue` swap. Tests likely don't observe which iteration the \
             loop exited on. Assert on the loop's side effects, not just the final state."
        }
        Operator::RemoveDecorator => {
            "decorator removed (e.g. `@cache`, `@property`). Tests likely don't exercise \
             the decorator's effect; add one that does."
        }
        Operator::DefaultArgToNone => {
            "default arg replaced with `None`. Tests likely always pass the argument \
             explicitly. Add a test that calls without it."
        }
        Operator::LambdaBodyToNone => {
            "lambda body replaced with `None`. Tests likely don't invoke the lambda \
             or don't assert its return value."
        }
        Operator::SliceBoundDrop | Operator::SliceStepMutate => {
            "slice bounds/step mutated. Tests likely don't assert on slice contents at \
             the boundary; add a case sensitive to off-by-one."
        }
        Operator::KeywordArgDrop => {
            "keyword arg dropped. Tests likely pass this kwarg but don't assert on the \
             behavior it controls."
        }
        Operator::DictItemDrop => {
            "dict item dropped. Tests likely don't read this key; assert it is present \
             with the expected value."
        }
        Operator::ArgToNone => {
            "call argument replaced with `None`. Tests likely don't assert on behavior \
             that depends on this argument's value. Add a case where the argument matters."
        }
        Operator::NoneToValue => {
            "`None` replaced with a value. Tests likely never exercise the `is None` / \
             optional-default branch. Add a case that distinguishes `None` from a value."
        }
        Operator::ExprToNone => {
            "expression replaced with `None` (call result / attribute / subscript). \
             Tests likely don't assert on the value this expression produces."
        }
        Operator::PositionalDrop => {
            "positional argument or container element dropped. Tests likely don't \
             observe the missing item; assert on behavior that depends on it."
        }
        Operator::StringCaseSwap => {
            "string literal case-swapped. Tests likely compare case-insensitively or \
             don't assert the exact string; assert the exact value."
        }
        Operator::ExceptionClassSwap | Operator::BareExcept => {
            "exception handling mutated. Tests likely assert on a value but don't assert \
             the exception type. Add a `pytest.raises(SpecificError)` test."
        }
        Operator::ZeroIterationForLoop | Operator::OneIterationForLoop => {
            "loop iteration count mutated. Tests likely don't assert on the number of \
             iterations or their cumulative effect."
        }
        Operator::AwaitDrop => {
            "`await` dropped — the expression now yields the coroutine/awaitable \
             instead of its result. Tests likely don't assert on the awaited value. \
             Add an assertion on what the awaited call returns."
        }
        Operator::AsyncForToSync | Operator::AsyncWithToSync => {
            "`async` dropped from an `async for` / `async with`. Tests likely never \
             drive this async path under a running loop. Add a test that awaits the \
             coroutine so the async iteration / context manager actually executes."
        }
        Operator::MatchGuardNegate => {
            "`match`/`case` guard negated (`if g` → `if not (g)`). Tests likely don't \
             cover both sides of the guard. Add a case where the guard's truth value \
             decides which arm handles the subject."
        }
        Operator::RaiseFromDrop => {
            "explicit exception chaining dropped (`raise X from e` → `raise X`). Tests \
             likely assert the exception type but not `__cause__`. Assert on \
             `exc.__cause__` (or use `pytest.raises(...)` and inspect `.value.__cause__`)."
        }
        Operator::NumericTypeSwap => {
            "numeric type annotation swapped (`int` ↔ `float`). Only observable when \
             the type is enforced at runtime (pydantic / dataclass validation, \
             `beartype`). Add a test that feeds a value the swapped type would coerce \
             or reject differently."
        }
        Operator::OptionalTypeDrop => {
            "optionality dropped from an annotation (`Optional[T]` / `T | None` → `T`). \
             If the type is runtime-validated, passing `None` should now be rejected. \
             Add a test that passes `None` and asserts it is accepted (or rejected)."
        }
        Operator::ContainerTypeSwap => {
            "container type annotation swapped (`list` → `tuple`, `set` → `frozenset`). \
             Observable under runtime validation/coercion. Add a test that depends on \
             the concrete container type the annotation declares."
        }
        Operator::Custom(_) => {
            "changed by one of this project's own operators (`custom_ops`). Add a test \
             that asserts on the behavior the diff changes."
        }
    }
}

pub(crate) fn operator_slug(op: Operator) -> &'static str {
    match op {
        Operator::BoundaryShift => "boundary",
        Operator::CompareOpSwap => "compare",
        Operator::ArithOpSwap => "arith",
        Operator::BoolOpSwap | Operator::BoolOperandDrop | Operator::BoolOpToConst => "bool_logic",
        Operator::RelationalToEquality | Operator::CompareToConst | Operator::RegionRest => {
            "compare"
        }
        Operator::NotInsertion => "negation",
        Operator::ReturnValueToNone | Operator::AssignValueToNone => "return_value",
        Operator::ConstantReplace
        | Operator::NumberShift
        | Operator::NumberToZero
        | Operator::NumberToNeg => "constant",
        Operator::StringToEmpty | Operator::StringSentinel | Operator::BytesSentinel => "literal",
        Operator::AugAssignSwap => "aug_assign",
        Operator::UnaryOpSwap => "unary",
        Operator::BreakContinueSwap => "loop_exit",
        Operator::RemoveDecorator => "decorator",
        Operator::DefaultArgToNone => "default_arg",
        Operator::LambdaBodyToNone => "lambda_body",
        Operator::SliceBoundDrop | Operator::SliceStepMutate => "slice",
        Operator::KeywordArgDrop => "kwarg",
        Operator::DictItemDrop => "dict_item",
        Operator::ArgToNone => "arg_value",
        Operator::NoneToValue => "none_value",
        Operator::ExceptionClassSwap | Operator::BareExcept | Operator::RaiseFromDrop => {
            "exception"
        }
        Operator::ZeroIterationForLoop | Operator::OneIterationForLoop => "loop_count",
        Operator::AwaitDrop | Operator::AsyncForToSync | Operator::AsyncWithToSync => "async",
        Operator::MatchGuardNegate => "match",
        Operator::NumericTypeSwap | Operator::OptionalTypeDrop | Operator::ContainerTypeSwap => {
            "type_annotation"
        }
        Operator::ExprToNone => "return_value",
        Operator::PositionalDrop => "arg_value",
        Operator::StringCaseSwap => "literal",
        Operator::Custom(_) => "custom",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_hint_covers_every_variant() {
        for &op in Operator::all() {
            assert!(!operator_hint(op).is_empty(), "missing hint for {op:?}");
            assert!(!operator_slug(op).is_empty(), "missing slug for {op:?}");
        }
    }

    #[test]
    fn name_is_unique_per_variant() {
        let mut seen = HashSet::new();
        for op in Operator::all() {
            assert!(seen.insert(op.name()), "duplicate name: {}", op.name());
        }
    }

    #[test]
    fn all_covers_every_variant() {
        // Cheap proxy: kick `name()` on every variant via `all()` and assert
        // none panic and the count matches the expected total (30 stable + 5
        // profile-gated + 8 experimental + 3 parity). Update when
        // adding/removing operators.
        assert_eq!(Operator::all().len(), 46);
        let gated = Operator::all()
            .iter()
            .filter(|o| o.is_profile_gated())
            .count();
        assert_eq!(gated, 5);
        let experimental_count = Operator::all()
            .iter()
            .filter(|o| o.is_experimental())
            .count();
        assert_eq!(experimental_count, 8);
        let parity_count = Operator::all().iter().filter(|o| o.is_parity()).count();
        assert_eq!(parity_count, 3);
    }

    #[test]
    fn from_name_roundtrip() {
        for op in Operator::all() {
            assert_eq!(Operator::from_name(op.name()), Some(*op));
            // Also without the exp: prefix.
            let bare = op.name().strip_prefix("exp:").unwrap_or(op.name());
            assert_eq!(Operator::from_name(bare), Some(*op));
        }
    }

    #[test]
    fn json_name_is_cli_name_without_prefix() {
        for op in Operator::all() {
            let bare = op
                .name()
                .strip_prefix("exp:")
                .or_else(|| op.name().strip_prefix("parity:"))
                .unwrap_or(op.name());
            assert_eq!(serde_json::to_value(op).unwrap(), bare, "{op:?}");
        }
        let old: Operator = serde_json::from_str("\"relational-to-equality\"").unwrap();
        assert_eq!(old, Operator::RelationalToEquality);
    }

    /// Stable operator names (no `exp:` / `parity:` prefix), from the enum.
    fn stable_op_names() -> HashSet<String> {
        Operator::all()
            .iter()
            .filter(|o| !o.is_experimental() && !o.is_parity() && !o.is_profile_gated())
            .map(|o| o.name().to_string())
            .collect()
    }

    /// Every number that immediately precedes the word "stable" in `text`
    /// (e.g. "26 stable operators" → 26). Used to catch prose like
    /// "24 stable operators" drifting from the enum.
    fn stable_count_claims(text: &str) -> Vec<usize> {
        let b = text.as_bytes();
        let needle = b" stable";
        let mut out = Vec::new();
        let mut i = 0;
        while i + needle.len() <= b.len() {
            if &b[i..i + needle.len()] == needle {
                let mut j = i; // index of the space before "stable"
                while j > 0 && b[j - 1].is_ascii_digit() {
                    j -= 1;
                }
                if j < i {
                    out.push(std::str::from_utf8(&b[j..i]).unwrap().parse().unwrap());
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
        out
    }

    /// Guard against the docs drifting from the operator catalogue — the exact
    /// failure the "24 stable" bug was (enum said 26, five docs + a comparison
    /// table said 24). Binds three doc surfaces to `Operator::all()`:
    ///   1. `stable.md`'s table must list EXACTLY the stable operators.
    ///   2. Every "N stable" prose claim across docs must equal the real count.
    ///   3. The landscape comparison row's count cell must equal it too.
    #[test]
    fn docs_stay_in_sync_with_operator_catalogue() {
        use walkdir::WalkDir;

        let stable = stable_op_names();
        let stable_count = stable.len();
        let docs = concat!(env!("CARGO_MANIFEST_DIR"), "/docs");

        // 1. stable.md table == enum stable set.
        let stable_md = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/reference/operators/stable.md"
        ))
        .expect("read stable.md");
        let documented: HashSet<String> = stable_md
            .lines()
            .filter_map(|l| {
                // Table rows look like: `| \`op-name\` | example |`
                let l = l.trim_start();
                let rest = l.strip_prefix("| `")?;
                let end = rest.find('`')?;
                Some(rest[..end].to_string())
            })
            .filter(|name| stable.contains(name) || !name.contains(' '))
            .collect();
        assert_eq!(
            documented,
            stable,
            "stable.md table is out of sync with the Operator enum.\n  \
             missing from doc: {:?}\n  extra in doc: {:?}",
            stable.difference(&documented).collect::<Vec<_>>(),
            documented.difference(&stable).collect::<Vec<_>>(),
        );

        // 2. Every "N stable" prose claim across all docs.
        for entry in WalkDir::new(docs).into_iter().filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "md") {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap_or_default();
            for n in stable_count_claims(&text) {
                assert_eq!(
                    n,
                    stable_count,
                    "`{n} stable` in {} disagrees with the enum ({stable_count} stable). \
                     Update the doc (or the enum).",
                    path.display(),
                );
            }
        }

        // 3. Landscape comparison table: the row labelled
        //    "Operator catalogue (stable)" — its first integer cell.
        let landscape = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/concepts/landscape.md"
        ))
        .expect("read landscape.md");
        let row = landscape
            .lines()
            .find(|l| l.contains("Operator catalogue (stable)"))
            .expect("landscape.md has an 'Operator catalogue (stable)' row");
        let first_int: usize = row
            .split(|c: char| !c.is_ascii_digit())
            .find(|s| !s.is_empty())
            .expect("a number in the catalogue row")
            .parse()
            .unwrap();
        assert_eq!(
            first_int, stable_count,
            "landscape.md comparison table says {first_int} stable operators; enum has {stable_count}"
        );
    }

    /// Leading `X.Y.Z` semver at the start of `s`, if any.
    fn leading_semver(s: &str) -> Option<String> {
        let tok: String = s
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() >= 3
            && parts[..3]
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            Some(format!("{}.{}.{}", parts[0], parts[1], parts[2]))
        } else {
            None
        }
    }

    /// Guard against doc version strings drifting from the crate version — the
    /// `0.1.0` vs `0.2.2` bug. Scans docs for `fermut <semver>` / `fermut is at
    /// <semver>` and asserts each equals `CARGO_PKG_VERSION`. Bare semvers
    /// (mutmut 3.6.0, typer 0.26.7, …) are ignored — only versions attached to
    /// "fermut" count.
    #[test]
    fn docs_fermut_version_matches_crate() {
        use walkdir::WalkDir;
        let version = env!("CARGO_PKG_VERSION");
        let docs = concat!(env!("CARGO_MANIFEST_DIR"), "/docs");
        for entry in WalkDir::new(docs).into_iter().filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "md") {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap_or_default();
            for (i, _) in text.match_indices("fermut") {
                let rest = text[i + "fermut".len()..].trim_start();
                let rest = rest
                    .strip_prefix("is at ")
                    .map(str::trim_start)
                    .unwrap_or(rest);
                if let Some(v) = leading_semver(rest) {
                    assert_eq!(
                        v,
                        version,
                        "{} says `fermut {v}` but the crate is {version}",
                        path.display()
                    );
                }
            }
        }
    }

    /// Docs mark an unreleased feature "newer than v<current release>". Once the
    /// crate version moves on, the note must name the release that has it.
    #[test]
    fn docs_unreleased_notes_name_the_current_release() {
        let docs = concat!(env!("CARGO_MANIFEST_DIR"), "/docs");
        for entry in walkdir::WalkDir::new(docs)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
        {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            // Join wrapped lines, so a note split over two still matches.
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            for (i, m) in text.match_indices("newer than v") {
                if let Some(v) = leading_semver(&text[i + m.len()..]) {
                    assert_eq!(
                        v,
                        env!("CARGO_PKG_VERSION"),
                        "{}: \"newer than v{v}\" has shipped; say \"Needs vX.Y.Z or later\"",
                        entry.path().display()
                    );
                }
            }
        }
    }

    #[test]
    fn custom_names_round_trip_and_bad_ones_are_rejected() {
        let op = Operator::from_name("custom:drop-timeout").unwrap();
        assert_eq!(op.name(), "custom:drop-timeout");
        assert_eq!(Operator::from_name(" custom:drop-timeout "), Some(op));
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(json, "\"custom:drop-timeout\"");
        assert_eq!(serde_json::from_str::<Operator>(&json).unwrap(), op);
        for bad in [
            "custom:",
            "custom:A",
            "custom:a_b",
            "custom:a:b",
            "custom:a->b",
        ] {
            assert_eq!(Operator::from_name(bad), None, "{bad}");
            assert!(serde_json::from_value::<Operator>(bad.into()).is_err());
        }
        assert!(serde_json::from_str::<Operator>("\"arith-op-swp\"").is_err());
    }

    #[test]
    fn from_name_rejects_unknown() {
        assert_eq!(Operator::from_name("bogus"), None);
        assert_eq!(Operator::from_name(""), None);
    }

    #[test]
    fn is_experimental_matches_exp_prefix() {
        for op in Operator::all() {
            let prefixed = op.name().starts_with("exp:");
            assert_eq!(
                op.is_experimental(),
                prefixed,
                "operator {:?} prefix/flag mismatch",
                op
            );
        }
    }

    #[test]
    fn is_parity_matches_parity_prefix() {
        for op in Operator::all() {
            assert_eq!(
                op.is_parity(),
                op.name().starts_with("parity:"),
                "operator {:?} parity prefix/flag mismatch",
                op
            );
        }
    }

    #[test]
    fn swap_tables_have_no_identity_pairs() {
        for (orig, repl) in ARITH_SWAPS
            .iter()
            .chain(COMPARE_SWAPS)
            .chain(BOUNDARY_SWAPS)
            .chain(BOOL_SWAPS)
            .chain(AUG_ASSIGN_SWAPS)
            .chain(CONSTANT_SWAPS)
            .chain(CONTAINER_TYPE_SWAPS)
        {
            assert_ne!(orig, repl, "identity swap entry {orig:?} -> {repl:?}");
        }
    }
}

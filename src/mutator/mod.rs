//! Mutation generation.
//!
//! - `operators` — the set of supported mutation operators + lexeme swap tables.
//! - `custom` — the project's own operators (`custom_ops`), run in Python.
//! - `visitor` — AST traversal that emits candidate `Mutant`s for each
//!   operator on a single Python source file.
//! - `loader` — walks a source tree, opens each `.py` file, runs the visitor.
//! - `region` — ROR / logical region model behind the `--operators` profiles.
//! - `encoding` — handles UTF-8 BOM stripping and PEP 263 encoding directives.

pub mod custom;
pub mod encoding;
pub mod ignore;
mod lexeme;
pub mod loader;
pub mod operators;
pub mod region;
pub(crate) mod source;
mod text_range_serde;
pub mod visitor;

use std::path::{Path, PathBuf};

use ruff_text_size::TextRange;
use serde::{Deserialize, Serialize};

pub use loader::collect_from_roots;
#[cfg(test)]
pub(crate) use loader::collect_from_tree;
pub use operators::Operator;

/// A single source-level mutation: replace `range` in `file` with `replacement`.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mutant {
    /// `<file>@<byte offset>:<operator>:<original>-><replacement>`, with `exp:`
    /// before the operator for an experimental one and `parity:` for a parity
    /// one. Unique within a run; the file part is absolute.
    pub id: String,
    /// Absolute path of the source file.
    pub file: PathBuf,
    /// The mutation operator.
    pub operator: Operator,
    /// `[start, end]` byte offsets of the replaced text; `start` is the id's
    /// `@offset`.
    #[serde(with = "text_range_serde")]
    #[cfg_attr(test, schemars(with = "[u32; 2]"))]
    pub range: TextRange,
    /// The replaced text (the `range` span).
    pub original: String,
    /// What replaced it.
    pub replacement: String,
    /// 1-based line the mutated range starts on.
    pub line: u32,
    /// First line of the enclosing statement; differs from `line` on a
    /// continuation line.
    //
    // A continuation line can be absent from per-line coverage data even when
    // the statement ran — CPython folds a collection literal of three or more
    // constant elements onto the literal's first line, so the element lines
    // emit no line event. Coverage lookups therefore fall back to this line;
    // see [`crate::coverage::CoverageContexts::tests_for_mutant`] for
    // which continuation lines are affected and which are not.
    //
    // Defaults to `0` when absent from deserialized input (a report written
    // by an older version), which disables the fallback.
    #[serde(default)]
    pub stmt_line: u32,
    /// Header mutants only (decorator, parameter default, annotation): first
    /// line of the function body, whose coverage picks the tests. Absent
    /// otherwise.
    // The header runs once, at import, so its own line's coverage names only
    // import-time contexts. See
    // `crate::coverage::CoverageContexts::tests_for_mutant`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub body_line: u32,
    /// `<file>::<def>@<offset in def>:<operator>:<original>-><replacement>`:
    /// the id that survives edits elsewhere in the file. `<def>` is the
    /// enclosing top-level `def`/`class` (`name#2` for a second definition).
    /// Equal to `id` at module level. Absent in reports from fermut v0.9.3 and
    /// older.
    // File part absolute, like `id`; see `Mutant::relative_key`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// Present on compare and `and`/`or` mutants that the operator profiles
    /// model; absent elsewhere.
    // Single-op ordering compare, 2-operand `and`/`or` in truth position. See
    // `region` and the `--operators` profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<SiteTag>,
}

/// Where a mutant sits in the region model of its compare or `and`/`or`
/// site.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteTag {
    /// Byte offset of the whole compare or boolean expression, shared by the
    /// site's mutants.
    // Op-swap mutants' `range` is the operator token, while constant /
    // operand-drop mutants replace the whole node, so `range` can't group them.
    pub start: u32,
    /// Bitmask of the input regions where this mutant's truth differs from
    /// the original's.
    pub mask: region::DiffMask,
    /// `true` when it is in the site's dominator set: no sibling mutant
    /// subsumes it.
    pub minimal: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Mutant {
    /// `id` with its file part relative to `root`, the same at any checkout
    /// location. Cache keys and the `--sample`/`--shard` hashes use it, so a
    /// clone, worktree or CI cache restored at another path still matches.
    /// `id` itself stays absolute: reports and `merge` rely on it. Falls back
    /// to `id` when the file isn't under `root`.
    pub fn relative_id(&self, root: &Path) -> String {
        self.relative(&self.id, root)
    }

    /// [`Mutant::key`] (or `id` when a report predates it) relative to `root`:
    /// the id to print, hand around and cache verdicts under.
    pub fn relative_key(&self, root: &Path) -> String {
        self.relative(self.key_or_id(), root)
    }

    /// [`Mutant::key`], or `id` for a report that predates keys.
    pub fn key_or_id(&self) -> &str {
        if self.key.is_empty() {
            &self.id
        } else {
            &self.key
        }
    }

    fn relative(&self, id: &str, root: &Path) -> String {
        let abs = self.file.display().to_string();
        match (id.strip_prefix(&abs), self.file.strip_prefix(root)) {
            (Some(rest), Ok(rel)) => format!("{}{rest}", rel.display()),
            _ => id.to_string(),
        }
    }

    pub fn describe(&self) -> String {
        // Include the byte offset (`@N`, same value the id carries) so two
        // mutants of the same operator on the same line — e.g. both `<=` in
        // `lo <= x and x <= hi` — render as distinct rows instead of looking
        // like a duplicate. It also lets a reader map a list row back to its
        // full `<file>@<offset>:...` id.
        format!(
            "{}:{}@{} [{}] `{}` → `{}`",
            crate::util::display_path(&self.file),
            self.line,
            u32::from(self.range.start()),
            self.operator.name(),
            self.original,
            self.replacement
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mutant_at(start: u32, end: u32) -> Mutant {
        Mutant {
            id: format!("f.py@{start}:boundary-shift:<=-><"),
            file: PathBuf::from("f.py"),
            operator: Operator::BoundaryShift,
            range: TextRange::new(start.into(), end.into()),
            original: "<=".into(),
            replacement: "<".into(),
            line: 14,
            stmt_line: 14,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    #[test]
    fn relative_id_strips_the_root_from_the_file_part_only() {
        let mut m = mutant_at(3, 5);
        m.file = PathBuf::from("/a/clone/src/f.py");
        m.id = "/a/clone/src/f.py@3:boundary-shift:<=-><".into();
        assert_eq!(
            m.relative_id(Path::new("/a/clone")),
            Path::new("src/f.py").display().to_string() + "@3:boundary-shift:<=-><"
        );
        // Another checkout of the same file: same relative id.
        let mut other = m.clone();
        other.file = PathBuf::from("/b/wt/src/f.py");
        other.id = "/b/wt/src/f.py@3:boundary-shift:<=-><".into();
        assert_eq!(
            other.relative_id(Path::new("/b/wt")),
            m.relative_id(Path::new("/a/clone"))
        );
        // Outside the root: unchanged.
        assert_eq!(m.relative_id(Path::new("/elsewhere")), m.id);
    }

    #[test]
    fn describe_disambiguates_co_located_same_operator_mutants() {
        // `lo <= x and x <= hi` — two `<=` boundary-shifts on line 14. Without
        // the byte offset the rows are byte-identical and look like a dup.
        let a = mutant_at(216, 218).describe();
        let b = mutant_at(227, 229).describe();
        assert_ne!(a, b, "co-located same-op mutants must render distinctly");
        assert!(a.contains(":14@216"), "got: {a}");
        assert!(b.contains(":14@227"), "got: {b}");
    }
}

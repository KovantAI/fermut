//! `fermut run --mutant <SEL>` / `--status <STATUS>`: test only the chosen
//! mutants. [`resolve`] turns the selectors into a set of mutant ids against
//! the mutants generated this run, and [`SelectFilter`] admits only those.
//! Everything else is skipped as [`UNSELECTED_FILTER`], which is *not* the
//! shard placeholder name: these skips must never reach a `merge`.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{bail, Result};
use tracing::warn;

use super::Filter;
use crate::config::Selection;
use crate::mutator::Mutant;

/// Filter name on every mutant a selected run didn't choose.
pub const UNSELECTED_FILTER: &str = "unselected";

/// Filter name recorded on mutants left untested when `--max-time` runs out.
/// Callers (the PR gate, `skipped_by_filter`) match on this to tell a
/// budget-truncated run apart from a coverage/shard skip.
pub const TIME_BUDGET_FILTER: &str = "time-budget";

/// One mutant generated this run, in every form a selector may name it.
pub struct Candidate {
    /// `mutant.id` (absolute file part).
    pub id: String,
    /// [`Mutant::relative_id`] against the project root.
    pub rel: String,
    /// [`Mutant::relative_key`] (`file::def@offset:op:orig->repl`).
    pub key: String,
    /// [`Mutant::key`] (absolute file part, as `last.json` holds it).
    pub abs_key: String,
    /// [`Mutant::describe`], the row `run`/`show` print.
    pub describe: String,
}

/// The absolute ids `sel` picks out of `cands`. Each `--mutant` selector must
/// match at least one mutant, else an error listing the closest keys. A
/// `--status` key (relative) that no longer exists is counted and warned about.
pub fn resolve(sel: &Selection, cands: &[Candidate]) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for s in &sel.selectors {
        let hits = matching(s, cands);
        if hits.is_empty() {
            bail!(
                "no mutant matches `{s}`; closest keys:\n{}",
                closest(s, cands)
            );
        }
        ids.extend(hits.into_iter().map(|c| c.id.clone()));
    }
    let present: HashSet<&str> = cands.iter().map(|c| c.key.as_str()).collect();
    let stale = sel
        .ids
        .iter()
        .filter(|id| !present.contains(id.as_str()))
        .count();
    if stale > 0 {
        warn!("{stale} selected mutant(s) no longer exist: their code changed since the last run");
    }
    ids.extend(
        cands
            .iter()
            .filter(|c| sel.ids.contains(&c.key))
            .map(|c| c.id.clone()),
    );
    Ok(ids)
}

/// Exact id / relative id / key (either form); else a glob over the relative id or key;
/// else a substring of either or of `describe()`.
fn matching<'a>(s: &str, cands: &'a [Candidate]) -> Vec<&'a Candidate> {
    let pick = |f: &dyn Fn(&Candidate) -> bool| cands.iter().filter(|c| f(c)).collect::<Vec<_>>();
    let exact = pick(&|c| c.id == s || c.rel == s || c.key == s || c.abs_key == s);
    if !exact.is_empty() {
        return exact;
    }
    if s.contains(['*', '?', '[']) {
        if let Ok(g) = globset::Glob::new(s) {
            let m = g.compile_matcher();
            let hits = pick(&|c| m.is_match(&c.rel) || m.is_match(&c.key));
            if !hits.is_empty() {
                return hits;
            }
        }
    }
    pick(&|c| c.rel.contains(s) || c.key.contains(s) || c.describe.contains(s))
}

/// Up to five keys whose key or relative id shares the longest prefix with `s`.
fn closest(s: &str, cands: &[Candidate]) -> String {
    let common = |a: &str| a.chars().zip(s.chars()).take_while(|(x, y)| x == y).count();
    let mut ranked: Vec<(usize, &str)> = cands
        .iter()
        .map(|c| (common(&c.rel).max(common(&c.key)), c.key.as_str()))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    ranked
        .iter()
        .take(5)
        .map(|(_, id)| format!("  {id}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Admits only the mutants [`resolve`] picked.
pub struct SelectFilter {
    ids: Arc<HashSet<String>>,
}

impl SelectFilter {
    pub fn new(ids: Arc<HashSet<String>>) -> Self {
        Self { ids }
    }
}

impl Filter for SelectFilter {
    fn name(&self) -> &'static str {
        UNSELECTED_FILTER
    }

    fn admits(&self, mutant: &Mutant) -> Result<bool> {
        Ok(self.ids.contains(&mutant.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(rel: &str, key: &str, describe: &str) -> Candidate {
        Candidate {
            id: format!("/abs/{rel}"),
            rel: rel.into(),
            key: key.into(),
            abs_key: format!("/abs/{key}"),
            describe: describe.into(),
        }
    }

    fn cands() -> Vec<Candidate> {
        vec![
            cand(
                "src/m.py@40:boundary-shift:<=-><",
                "src/m.py::bar@12:boundary-shift:<=-><",
                "src/m.py:3@40 [boundary-shift] `<=` → `<`",
            ),
            cand(
                "src/m.py@80:arith-op-swap:+->-",
                "src/m.py::baz@4:arith-op-swap:+->-",
                "src/m.py:7@80 [arith-op-swap] `+` → `-`",
            ),
            cand(
                "src/n.py@10:arith-op-swap:*->/",
                "src/n.py@10:arith-op-swap:*->/",
                "src/n.py:1@10 [arith-op-swap] `*` → `/`",
            ),
        ]
    }

    fn pick(selectors: &[&str]) -> Result<Vec<String>> {
        let sel = Selection {
            selectors: selectors.iter().map(|s| s.to_string()).collect(),
            ids: HashSet::new(),
            ..Default::default()
        };
        let mut ids: Vec<String> = resolve(&sel, &cands())?.into_iter().collect();
        ids.sort();
        Ok(ids)
    }

    #[test]
    fn exact_relative_absolute_and_def_relative_ids_match() {
        let want = vec!["/abs/src/m.py@40:boundary-shift:<=-><".to_string()];
        assert_eq!(pick(&["src/m.py@40:boundary-shift:<=-><"]).unwrap(), want);
        assert_eq!(
            pick(&["/abs/src/m.py@40:boundary-shift:<=-><"]).unwrap(),
            want
        );
        assert_eq!(
            pick(&["src/m.py::bar@12:boundary-shift:<=-><"]).unwrap(),
            want
        );
        assert_eq!(
            pick(&["/abs/src/m.py::bar@12:boundary-shift:<=-><"]).unwrap(),
            want
        );
    }

    #[test]
    fn glob_and_substring_match_several() {
        assert_eq!(
            pick(&["src/m.py*"]).unwrap(),
            [
                "/abs/src/m.py@40:boundary-shift:<=-><",
                "/abs/src/m.py@80:arith-op-swap:+->-"
            ]
        );
        assert_eq!(
            pick(&["*::baz@*"]).unwrap(),
            ["/abs/src/m.py@80:arith-op-swap:+->-"]
        );
        // Substring of `describe()`, and of the key.
        assert_eq!(
            pick(&["n.py:1@10"]).unwrap(),
            ["/abs/src/n.py@10:arith-op-swap:*->/"]
        );
        assert_eq!(pick(&["::bar@"]).unwrap().len(), 1);
        // Union across selectors.
        assert_eq!(pick(&["::bar@", "n.py"]).unwrap().len(), 2);
    }

    #[test]
    fn no_match_errors_with_closest_keys() {
        let err = pick(&["src/m.py@41"]).unwrap_err().to_string();
        assert!(err.contains("no mutant matches `src/m.py@41`"), "{err}");
        assert!(err.contains("src/m.py::bar@12:boundary-shift"), "{err}");
    }

    #[test]
    fn status_ids_select_and_stale_ones_are_tolerated() {
        let sel = Selection {
            selectors: Vec::new(),
            ids: [
                "src/m.py::baz@4:arith-op-swap:+->-".to_string(),
                "src/gone.py@1:arith-op-swap:+->-".to_string(),
            ]
            .into(),
            ..Default::default()
        };
        let ids = resolve(&sel, &cands()).unwrap();
        assert_eq!(
            ids,
            HashSet::from(["/abs/src/m.py@80:arith-op-swap:+->-".to_string()])
        );
    }

    #[test]
    fn filter_admits_only_selected_and_is_not_a_shard_placeholder() {
        let f = SelectFilter::new(Arc::new(HashSet::from(["a".to_string()])));
        let mut m = crate::mutator::Mutant {
            id: "a".into(),
            file: "a.py".into(),
            operator: crate::mutator::Operator::ArithOpSwap,
            range: ruff_text_size::TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        };
        assert!(f.admits(&m).unwrap());
        m.id = "b".into();
        assert!(!f.admits(&m).unwrap());
        assert_ne!(f.name(), super::super::shard::SHARD_FILTER_NAME);
    }
}

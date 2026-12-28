//! Mutant ledger: `.fermut/ledger.toml` marks mutants, by key, as
//! `equivalent` or `accepted`, with a reason and an optional author. It lets a
//! codebase adopt fermut without scattering `# fermut: ignore` markers.
//!
//! ```toml
//! [[mutant]]
//! key = "src/pkg/mod.py::parse@12:ror:<-><="   # from `fermut show --format ids`
//! kind = "equivalent"                           # or "accepted"
//! reason = "bounds are checked by the caller"
//! author = "dror"                               # optional
//! ```
//!
//! Applied after the run, before the report and history entry are built, and
//! again by [`crate::report::load`], so report readers see ledger edits
//! without a re-run: a `survived` or `error` mutant with an entry becomes
//! `equivalent` (source `ledger:<kind>`) and leaves the score's denominator.
//! The cache keeps the real verdict, so deleting an entry takes effect on
//! the next warm run. `fermut run` reports an entry as stale when its mutant
//! was killed, or its key matches no mutant of a file the run covered;
//! `fermut ledger prune --stale` removes those, `ledger remove` any.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::outcome::MutantOutcome;

/// Default ledger location, beside the cache under `<artifact_root>/.fermut/`.
pub fn default_ledger_path(artifact_root: &Path) -> PathBuf {
    artifact_root.join(".fermut").join("ledger.toml")
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    #[serde(default)]
    mutant: Vec<Entry>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) kind: Kind,
    pub(crate) reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Equivalent,
    Accepted,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Equivalent => "equivalent",
            Self::Accepted => "accepted",
        }
    }
}

/// Read the ledger; a missing file is an empty ledger. A malformed one is an
/// error: silently ignoring it would change the score.
pub(crate) fn load(path: &Path) -> Result<Vec<Entry>> {
    let text = read(path)?;
    let mut ledger: Ledger =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    for e in &mut ledger.mutant {
        e.key = slashed(&e.key);
    }
    let mut seen = HashSet::new();
    for e in &ledger.mutant {
        anyhow::ensure!(
            !e.reason.trim().is_empty(),
            "{}: entry {} has an empty reason",
            path.display(),
            e.key
        );
        anyhow::ensure!(
            seen.insert(e.key.as_str()),
            "{}: duplicate entry {}",
            path.display(),
            e.key
        );
    }
    Ok(ledger.mutant)
}

/// The ledger's text; a missing file reads as empty.
fn read(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Append `new` to the ledger at `path`, creating it if needed. Text is
/// appended, so existing comments and layout survive. Refuses a key the
/// ledger already has, and validates the result like [`apply`] would.
pub(crate) fn add(path: &Path, new: Vec<Entry>) -> Result<()> {
    let existing = load(path)?;
    for e in &new {
        anyhow::ensure!(
            !existing.iter().any(|x| x.key == e.key),
            "{} already has an entry for {}",
            path.display(),
            e.key
        );
    }
    let mut text = read(path)?;
    if !text.is_empty() && !text.ends_with("\n\n") {
        text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
    }
    text.push_str(&toml::to_string(&Ledger { mutant: new })?);
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::write(tmp.path(), &text)?;
    // Validate (empty reasons, duplicates within `new`) before replacing.
    load(tmp.path()).context("the new ledger would not load")?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Remove the entries with these keys from the ledger at `path`, editing the
/// text so other entries and their comments survive (comment lines right
/// above a removed `[[mutant]]` go with it). Every key must be in the
/// ledger, or nothing changes.
pub(crate) fn remove(path: &Path, keys: &[String]) -> Result<()> {
    let existing = load(path)?;
    let gone: HashSet<String> = keys.iter().map(|k| slashed(k)).collect();
    for k in &gone {
        anyhow::ensure!(
            existing.iter().any(|e| &e.key == k),
            "{} has no entry for {k}",
            path.display()
        );
    }
    let text = read(path)?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    // Block starts: each `[[mutant]]` header, pulled up over the comment
    // lines directly above it.
    let mut starts: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if l.trim() == "[[mutant]]" {
            let mut s = i;
            while s > 0 && lines[s - 1].trim_start().starts_with('#') {
                s -= 1;
            }
            starts.push(s);
        }
    }
    let mut out = String::new();
    let head = starts.first().copied().unwrap_or(lines.len());
    out.extend(lines[..head].iter().copied());
    for (n, &s) in starts.iter().enumerate() {
        let e = starts.get(n + 1).copied().unwrap_or(lines.len());
        let block: String = lines[s..e].concat();
        let entry: Ledger = toml::from_str(&block)
            .with_context(|| format!("parsing an entry of {}", path.display()))?;
        if !entry.mutant.iter().any(|m| gone.contains(&slashed(&m.key))) {
            out.push_str(&block);
        }
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::write(tmp.path(), &out)?;
    let left = load(tmp.path()).context("the new ledger would not load")?;
    anyhow::ensure!(
        left.len() + gone.len() == existing.len(),
        "{}: could not remove the entries cleanly; edit it by hand",
        path.display()
    );
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Entries `outcomes` (verdicts as run, before the ledger) prove stale, with
/// why: the mutant is now detected, or its key matches no mutant of a file
/// the run covered (a run scoped to other files says nothing about it).
pub(crate) fn stale(
    entries: &[Entry],
    root: &Path,
    outcomes: &[MutantOutcome],
) -> Vec<(String, &'static str)> {
    let by_key: HashMap<&str, &Entry> = entries.iter().map(|e| (e.key.as_str(), e)).collect();
    let mut matched: HashSet<&str> = HashSet::new();
    let mut files: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for o in outcomes {
        let m = o.mutant();
        let rel = key_of(m, root);
        files.insert(file_part(&rel).to_string());
        let Some(entry) = by_key
            .get(rel.as_str())
            .or_else(|| by_key.get(slashed(&m.key).as_str()))
        else {
            continue;
        };
        matched.insert(entry.key.as_str());
        if matches!(
            o,
            MutantOutcome::Killed { .. } | MutantOutcome::TimedOut { .. }
        ) {
            out.push((entry.key.clone(), DETECTED));
        }
    }
    for e in entries {
        if !matched.contains(e.key.as_str()) && files.contains(file_part(&e.key)) {
            out.push((e.key.clone(), GONE));
        }
    }
    out
}

const DETECTED: &str = "the mutant is now detected";
const GONE: &str = "no such mutant (source edited?)";

/// Rewrite `outcomes` by the ledger at `path`; keys are relative to `root`
/// (absolute keys match too). Returns how many outcomes were rewritten.
/// `warn_stale` logs stale entries: `fermut run` does, report readers don't.
pub fn apply(
    path: &Path,
    root: &Path,
    outcomes: &mut [MutantOutcome],
    warn_stale: bool,
) -> Result<usize> {
    let entries = load(path)?;
    if entries.is_empty() {
        return Ok(0);
    }
    if warn_stale {
        for (key, why) in stale(&entries, root, outcomes) {
            warn!(
                key = %key,
                path = %path.display(),
                "ledger entry is stale: {why}; remove it with `fermut ledger prune --stale` \
                 (or re-key it from `fermut show --format ids`)"
            );
        }
    }
    let by_key: HashMap<&str, &Entry> = entries.iter().map(|e| (e.key.as_str(), e)).collect();
    let mut applied = 0;
    for o in outcomes.iter_mut() {
        let m = o.mutant();
        let Some(entry) = by_key
            .get(key_of(m, root).as_str())
            .or_else(|| by_key.get(slashed(&m.key).as_str()))
        else {
            continue;
        };
        if ledgerable(o) {
            let reason = match &entry.author {
                Some(a) => format!("{} ({a})", entry.reason),
                None => entry.reason.clone(),
            };
            let source = format!("ledger:{}", entry.kind.label());
            *o = MutantOutcome::equivalent(Arc::clone(o.mutant_mut()), reason, source);
            applied += 1;
        }
    }
    Ok(applied)
}

/// `m`'s ledger key: relative to `root` and `/`-separated, so a ledger
/// committed on one OS matches on another.
pub(crate) fn key_of(m: &crate::mutator::Mutant, root: &Path) -> String {
    slashed(&m.relative_key(root))
}

fn slashed(key: &str) -> String {
    key.replace('\\', "/")
}

/// The outcomes a ledger entry rewrites: a test could still kill them.
pub(crate) fn ledgerable(o: &MutantOutcome) -> bool {
    matches!(
        o,
        MutantOutcome::Survived { .. } | MutantOutcome::Error { .. }
    )
}

fn file_part(key: &str) -> &str {
    key.split_once("::").map_or(key, |(f, _)| f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::Mutant;

    fn mutant(key: &str) -> Arc<Mutant> {
        Arc::new(Mutant {
            id: key.to_string(),
            file: PathBuf::from("/p/src/m.py"),
            operator: crate::mutator::Operator::CompareOpSwap,
            range: ruff_text_size::TextRange::new(0.into(), 1.into()),
            original: "<".into(),
            replacement: "<=".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: key.to_string(),
            site: None,
        })
    }

    fn ledger(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("ledger.toml");
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn apply_rewrites_survivors_and_errors_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger(
            dir.path(),
            r#"
[[mutant]]
key = "src/m.py::f@1:ror:<-><="
kind = "accepted"
reason = "legacy"
author = "ann"

[[mutant]]
key = "src/m.py::f@2:ror:<-><="
kind = "equivalent"
reason = "same"

[[mutant]]
key = "src/m.py::f@3:ror:<-><="
kind = "equivalent"
reason = "killed now"

[[mutant]]
key = "src/m.py::gone"
kind = "equivalent"
reason = "stale"
"#,
        );
        let mut outcomes = vec![
            MutantOutcome::survived(mutant("/p/src/m.py::f@1:ror:<-><=")),
            MutantOutcome::error(mutant("/p/src/m.py::f@2:ror:<-><="), "x".into()),
            MutantOutcome::killed(mutant("/p/src/m.py::f@3:ror:<-><=")),
            MutantOutcome::survived(mutant("/p/src/m.py::f@4:ror:<-><=")),
        ];
        let mut n = 0;
        let log = crate::util::logged(|| {
            n = apply(&path, Path::new("/p"), &mut outcomes, true).unwrap();
        });
        assert_eq!(n, 2);
        assert!(log.contains("the mutant is now detected"), "{log}");
        assert!(log.contains("no such mutant"), "{log}");
        let o = &outcomes[0];
        assert!(
            matches!(o, MutantOutcome::Equivalent { reason, source, .. }
                if reason == "legacy (ann)" && source == "ledger:accepted"),
            "{o:?}"
        );
        assert!(
            matches!(&outcomes[1], MutantOutcome::Equivalent { source, .. } if source == "ledger:equivalent")
        );
        assert_eq!(outcomes[2].status_label(), "killed");
        assert_eq!(outcomes[3].status_label(), "survived");
    }

    #[test]
    fn missing_ledger_is_empty_and_bad_ledger_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut outcomes = vec![MutantOutcome::survived(mutant("/p/src/m.py::k"))];
        assert_eq!(
            apply(
                &dir.path().join("none.toml"),
                Path::new("/p"),
                &mut outcomes,
                true
            )
            .unwrap(),
            0
        );
        // Unreadable (a directory): an error, not an empty ledger.
        assert!(apply(dir.path(), Path::new("/p"), &mut outcomes, true).is_err());
        for body in [
            "[[mutant]]\nkey = \"k\"\nkind = \"maybe\"\nreason = \"r\"\n",
            "[[mutant]]\nkey = \"k\"\nkind = \"accepted\"\nreason = \" \"\n",
            "[[mutant]]\nkey = \"k\"\nkind = \"accepted\"\nreason = \"r\"\n\
             [[mutant]]\nkey = \"k\"\nkind = \"accepted\"\nreason = \"r\"\n",
        ] {
            let path = ledger(dir.path(), body);
            assert!(
                apply(&path, Path::new("/p"), &mut outcomes, true).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn backslash_keys_match_slash_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger(
            dir.path(),
            "[[mutant]]\nkey = 'src\\m.py::k'\nkind = \"accepted\"\nreason = \"r\"\n",
        );
        assert_eq!(load(&path).unwrap()[0].key, "src/m.py::k");
        let mut outcomes = vec![MutantOutcome::survived(mutant("/p/src/m.py::k"))];
        assert_eq!(
            apply(&path, Path::new("/p"), &mut outcomes, false).unwrap(),
            1
        );
    }

    #[test]
    fn add_appends_keeps_comments_and_refuses_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".fermut").join("ledger.toml");
        let entry = |key: &str| Entry {
            key: key.into(),
            kind: Kind::Accepted,
            reason: "legacy \"quoted\"".into(),
            author: None,
        };
        add(&path, vec![entry("src/m.py::a")]).unwrap();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.insert_str(0, "# keep me\n");
        std::fs::write(&path, text).unwrap();
        add(&path, vec![entry("src/m.py::b")]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# keep me\n"), "{text}");
        let keys: Vec<String> = load(&path).unwrap().into_iter().map(|e| e.key).collect();
        assert_eq!(keys, ["src/m.py::a", "src/m.py::b"]);
        assert!(add(&path, vec![entry("src/m.py::a")]).is_err());
        assert!(add(&path, vec![entry("src/m.py::c"), entry("src/m.py::c")]).is_err());
        assert_eq!(
            load(&path).unwrap().len(),
            2,
            "failed add left the file alone"
        );
    }

    #[test]
    fn remove_drops_blocks_with_their_comments_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger(
            dir.path(),
            "# header\n\n# about a\n[[mutant]]\nkey = \"src/m.py::a\"\nkind = \"accepted\"\nreason = \"r\"\n\n\
             # about b\n[[mutant]]\nkey = 'src\\m.py::b'\nkind = \"accepted\"\nreason = \"r\"\n",
        );
        assert!(remove(&path, &["src/m.py::nope".into()]).is_err());
        remove(&path, &["src/m.py::b".into()]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# header\n\n# about a\n[[mutant]]"),
            "{text}"
        );
        assert!(!text.contains("about b"), "{text}");
        let keys: Vec<String> = load(&path).unwrap().into_iter().map(|e| e.key).collect();
        assert_eq!(keys, ["src/m.py::a"]);
    }

    #[test]
    fn stale_finds_detected_and_gone_entries_only_in_covered_files() {
        let entry = |key: &str| Entry {
            key: key.into(),
            kind: Kind::Accepted,
            reason: "r".into(),
            author: None,
        };
        let entries = [
            entry("src/m.py::f@1:ror:<-><="),
            entry("src/m.py::f@2:ror:<-><="),
            entry("src/m.py::gone"),
            entry("src/other.py::unseen"),
        ];
        let outcomes = [
            MutantOutcome::survived(mutant("/p/src/m.py::f@1:ror:<-><=")),
            MutantOutcome::killed(mutant("/p/src/m.py::f@2:ror:<-><=")),
        ];
        let got = stale(&entries, Path::new("/p"), &outcomes);
        assert_eq!(
            got,
            [
                ("src/m.py::f@2:ror:<-><=".to_string(), DETECTED),
                ("src/m.py::gone".to_string(), GONE),
            ]
        );
    }

    #[test]
    fn report_load_applies_the_ledger_without_a_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let mut m = (*mutant("x")).clone();
        m.file = root.join("src/m.py");
        m.key = format!("{}::f@1:ror:<-><=", m.file.display());
        let report = crate::report::Report::new(vec![MutantOutcome::survived(m)]);
        let last = root.join(".fermut/last.json");
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(&last, serde_json::to_string(&report).unwrap()).unwrap();
        assert_eq!(
            crate::report::load(&last).unwrap().outcomes[0].status_label(),
            "survived"
        );

        ledger(
            &root.join(".fermut"),
            "[[mutant]]\nkey = \"src/m.py::f@1:ror:<-><=\"\nkind = \"accepted\"\nreason = \"r\"\n",
        );
        let o = &crate::report::load(&last).unwrap().outcomes[0];
        assert!(
            matches!(o, MutantOutcome::Equivalent { source, .. } if source == "ledger:accepted"),
            "{o:?}"
        );
    }
}

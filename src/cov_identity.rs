//! Source identity for the `coverage` cache mode (the default).
//!
//! A cached verdict holds while the code its tests run is unchanged. Coverage
//! says which code that is: each covering test executed some top-level
//! defs and methods, in any source file. A mutant's identity hash is the global
//! layer (import-time code of every source file) plus, per covering test, a
//! digest of the defs and methods that test executed. Editing `foo` re-runs only
//! the mutants whose tests ran `foo`, and an edit in another file reaches the
//! mutants whose tests call into it — which neither `file` nor `scope` mode
//! sees.
//!
//! Import-time code goes into one global layer, not per test: coverage credits
//! a module's import to whichever test file happened to import it first (a
//! collect context), not to the tests that read its constants. That layer is
//! every module-level statement and decorator, every class body's own
//! statements (fields, enum members: a test that builds a dataclass runs none
//! of their lines), and every function coverage saw run under a collect
//! context (`app = create_app()` runs `create_app` at import). An edit to any
//! of those re-runs everything.
//!
//! Gaps: a module imported lazily inside a test credits its import-time
//! calls to that one test; and a mutant that steers a test into code the
//! baseline never ran, which is then edited, keeps its stale verdict until the
//! coverage DB is refreshed.

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::ast_hash;
use crate::coverage::CoverageContexts;
use crate::mutator::Mutant;

type LineTests = HashMap<u32, Vec<String>>;

pub struct CovIdentity {
    globals: String,
    /// Per test node id: digest of the top-level scopes it executed.
    tests: HashMap<String, String>,
}

impl CovIdentity {
    /// Parse every measured file and every mutated file once. The measured set
    /// comes from the coverage data, not from this run's PATH, so runs on
    /// different parts of a project share verdicts. `mutated` adds files the
    /// data doesn't list at all (outside the measured tree).
    /// Files under `tests` are left out: test edits are the test
    /// fingerprint's job, and a new test file mustn't re-run everything.
    pub fn build<'a>(
        ctx: &CoverageContexts,
        tests: &[PathBuf],
        mutated: impl IntoIterator<Item = &'a Path>,
    ) -> Self {
        let root = ctx.node_root();
        let tests: Vec<PathBuf> = tests
            .iter()
            .map(|t| t.canonicalize().unwrap_or_else(|_| t.clone()))
            .collect();
        let is_test = |p: &Path| tests.iter().any(|t| p.starts_with(t));
        // Sorted by path relative to the node root: deterministic, and the
        // same on another checkout location (a CI cache restore).
        let mut files: BTreeMap<String, (PathBuf, Option<&LineTests>)> = BTreeMap::new();
        for (path, lines) in ctx.files().filter(|(p, _)| !is_test(p)) {
            files.insert(rel(root, path), (path.to_path_buf(), Some(lines)));
        }
        for path in ctx.uncredited_files().filter(|p| !is_test(p)) {
            files.insert(rel(root, path), (path.to_path_buf(), None));
        }
        for path in mutated {
            let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            files.entry(rel(root, &canon)).or_insert((canon, None));
        }

        let mut globals = Sha256::new();
        globals.update(b"cov-globals:v3\n");
        // Functions that ran at import (`app = create_app()`): credited to a
        // collect context, not to the tests that use what they built.
        let mut import_time: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut ran: HashMap<&str, BTreeSet<(usize, usize)>> = HashMap::new();
        let mut scope_hashes: Vec<Vec<String>> = Vec::with_capacity(files.len());
        for (i, (name, (path, lines))) in files.iter().enumerate() {
            globals.update(name.as_bytes());
            globals.update(b"\n");
            let Some(layout) = ast_hash::scope_layout(path) else {
                // Unparseable: any byte change re-runs everything.
                if let Ok(bytes) = std::fs::read(path) {
                    globals.update(Sha256::digest(&bytes));
                }
                scope_hashes.push(Vec::new());
                continue;
            };
            globals.update(layout.globals.as_bytes());
            globals.update(b"\n");
            for (line, ids) in lines.iter().copied().flatten() {
                let Some(s) = layout.scope_at(*line) else {
                    continue; // module level: in the global layer
                };
                for id in ids {
                    ran.entry(id.as_str()).or_default().insert((i, s));
                    if !id.contains("::") {
                        import_time.insert((i, s));
                    }
                }
            }
            scope_hashes.push(layout.scopes.into_iter().map(|s| s.hash).collect());
        }

        let names: Vec<&String> = files.keys().collect();
        for &(f, s) in &import_time {
            globals.update(names[f].as_bytes());
            globals.update(b"|");
            globals.update(scope_hashes[f][s].as_bytes());
            globals.update(b"\n");
        }
        let tests = ran
            .into_iter()
            .map(|(id, set)| {
                let mut h = Sha256::new();
                for (f, s) in set {
                    h.update(names[f].as_bytes());
                    h.update(b"|");
                    h.update(scope_hashes[f][s].as_bytes());
                    h.update(b"\n");
                }
                (id.to_string(), hex::encode(h.finalize()))
            })
            .collect();
        Self {
            globals: hex::encode(globals.finalize()),
            tests,
        }
    }

    /// Digest of what one test runs: the global layer plus the scopes it
    /// executed. While this and the test's own source are unchanged, the test
    /// passes or fails against a mutant as it did before, whatever else in the
    /// source moved: a cached kill by it holds, and a survivor needn't re-run it.
    pub fn test_digest(&self, test: &str) -> String {
        let mut h = Sha256::new();
        h.update(b"cov-killer:v1\n");
        h.update(self.globals.as_bytes());
        h.update(b"\n");
        h.update(self.tests.get(test).map_or("", String::as_str).as_bytes());
        hex::encode(h.finalize())
    }

    /// Identity hash for `mutant`, or `None` when coverage doesn't reach it
    /// (the caller falls back to the file hash).
    pub fn hash_for(&self, ctx: &CoverageContexts, mutant: &Mutant) -> Option<String> {
        let mut ids: Vec<&String> = ctx.tests_for_mutant(mutant)?.iter().collect();
        if ids.is_empty() {
            return None;
        }
        ids.sort();
        let mut h = Sha256::new();
        h.update(b"cov:v1\n");
        h.update(self.globals.as_bytes());
        for id in ids {
            h.update(b"\n");
            h.update(id.as_bytes());
            h.update(b"=");
            h.update(self.tests.get(id).map_or("", String::as_str).as_bytes());
        }
        Some(hex::encode(h.finalize()))
    }
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::Operator;
    use ruff_text_size::TextRange;

    fn mutant_at(file: &Path, line: u32) -> Mutant {
        Mutant {
            id: "t".into(),
            file: file.to_path_buf(),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line,
            stmt_line: line,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    /// Identity hashes of mutants on `lines` of `mod.py`, given its source,
    /// `util.py`'s and a coverage.json `contexts` body for both files.
    fn hashes<const N: usize>(
        module: &str,
        util: &str,
        files: &str,
        lines: [u32; N],
    ) -> [String; N] {
        let tmp = tempfile::tempdir().unwrap();
        let py = tmp.path().join("mod.py");
        std::fs::write(&py, module).unwrap();
        std::fs::write(tmp.path().join("util.py"), util).unwrap();
        let cov_path = tmp.path().join("coverage.json");
        std::fs::write(&cov_path, format!(r#"{{"files": {{{files}}}}}"#)).unwrap();
        let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
        let id = CovIdentity::build(&cov, &[tmp.path().join("tests")], [py.as_path()]);
        lines.map(|line| id.hash_for(&cov, &mutant_at(&py, line)).unwrap())
    }

    /// Line 3 (`bar`, run by test_a, which also runs `util.helper`), line 5
    /// (`foo`, run by test_b) and line 1 (import time: collecting `tests/t.py`
    /// also ran the `def foo` line).
    fn cov_hashes(module: &str, util: &str) -> [String; 3] {
        let files = r#"
            "mod.py": {"contexts": {
                "1": ["tests/t.py|collect"], "4": ["tests/t.py|collect"],
                "3": ["tests/t.py::test_a|run"], "5": ["tests/t.py::test_b|run"]}},
            "util.py": {"contexts": {"2": ["tests/t.py::test_a|run"]}}"#;
        hashes(module, util, files, [3, 5, 1])
    }

    const MOD: &str =
        "import util\ndef bar(x):\n    return x + util.helper()\ndef foo(x):\n    return x * 2\n";
    const UTIL: &str = "def helper():\n    return 3\n";

    #[test]
    fn tracks_only_the_code_a_mutants_tests_ran() {
        let [bar, foo, import] = cov_hashes(MOD, UTIL);

        // Editing foo's body: bar's tests never ran foo, and importing the
        // module ran only foo's `def` line, not its body.
        let [bar2, foo2, import2] = cov_hashes(&MOD.replace("x * 2", "x * 3"), UTIL);
        assert_eq!(bar, bar2);
        assert_ne!(foo, foo2);
        assert_eq!(import, import2);

        // Editing another file's function bar's test calls: bar re-runs, foo doesn't.
        let [bar3, foo3, _] = cov_hashes(MOD, &UTIL.replace('3', "4"));
        assert_ne!(bar, bar3);
        assert_eq!(foo, foo3);

        // Import-time code anywhere re-runs everything.
        let [bar4, foo4, import4] = cov_hashes(MOD, &format!("LIMIT = 1\n{UTIL}"));
        assert_ne!(bar, bar4);
        assert_ne!(foo, foo4);
        assert_ne!(import, import4);

        // A comment, or a new undecorated helper no test runs: nothing re-runs.
        let all = [bar, foo, import];
        let reformatted = MOD.replace("def foo(x):\n", "def foo(x):  # doubled\n");
        assert_eq!(cov_hashes(&reformatted, UTIL), all);
        let helper = format!("{MOD}def unused():\n    return 0\n");
        assert_eq!(cov_hashes(&helper, UTIL), all);
    }

    /// `test_digest` of test_a (runs `bar` + `util.helper`) and test_b
    /// (runs `foo`), with `cov_hashes`' coverage.
    fn test_digests(module: &str, util: &str) -> [String; 2] {
        let tmp = tempfile::tempdir().unwrap();
        let py = tmp.path().join("mod.py");
        std::fs::write(&py, module).unwrap();
        std::fs::write(tmp.path().join("util.py"), util).unwrap();
        let cov_path = tmp.path().join("coverage.json");
        std::fs::write(
            &cov_path,
            r#"{"files": {
            "mod.py": {"contexts": {
                "1": ["tests/t.py|collect"], "4": ["tests/t.py|collect"],
                "3": ["tests/t.py::test_a|run"], "5": ["tests/t.py::test_b|run"]}},
            "util.py": {"contexts": {"2": ["tests/t.py::test_a|run"]}}}}"#,
        )
        .unwrap();
        let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
        let id = CovIdentity::build(&cov, &[tmp.path().join("tests")], [py.as_path()]);
        ["tests/t.py::test_a", "tests/t.py::test_b"].map(|t| id.test_digest(t))
    }

    #[test]
    fn test_digest_tracks_only_the_killers_own_code() {
        let [a, b] = test_digests(MOD, UTIL);
        assert_ne!(a, b);
        // foo's body: only test_b ran it.
        let [a2, b2] = test_digests(&MOD.replace("x * 2", "x * 3"), UTIL);
        assert_eq!(a, a2);
        assert_ne!(b, b2);
        // util.helper: only test_a ran it.
        let [a3, b3] = test_digests(MOD, &UTIL.replace('3', "4"));
        assert_ne!(a, a3);
        assert_eq!(b, b3);
        // Import-time code reaches every killer.
        let [a4, b4] = test_digests(MOD, &format!("LIMIT = 1\n{UTIL}"));
        assert_ne!(a, a4);
        assert_ne!(b, b4);
    }

    /// Mutants on line 4 (`Api.one`, run by test_a) and line 6 (`Api.two`,
    /// run by test_b) of `module`.
    fn method_hashes(module: &str) -> [String; 2] {
        let files = r#""mod.py": {"contexts": {
            "4": ["tests/t.py::test_a|run"], "6": ["tests/t.py::test_b|run"]}}"#;
        hashes(module, "", files, [4, 6])
    }

    const METHODS: &str = "class Api:\n    LIMIT = 1\n    def one(self):\n        return 1\n    def two(self):\n        return 2\n";

    #[test]
    fn a_method_edit_reaches_only_that_methods_tests() {
        let [one, two] = method_hashes(METHODS);
        let [one2, two2] = method_hashes(&METHODS.replace("return 2", "return 3"));
        assert_eq!(one, one2);
        assert_ne!(two, two2);
        // The class header (bases) reaches every method.
        let [one3, two3] = method_hashes(&METHODS.replace("class Api:", "class Api(Base):"));
        assert_ne!(one, one3);
        assert_ne!(two, two3);
        // A class field is import-time code: everything.
        let [one4, two4] = method_hashes(&METHODS.replace("LIMIT = 1", "LIMIT = 2"));
        assert_ne!(one, one4);
        assert_ne!(two, two4);
    }

    /// Line 9 (`bar`, run by test_a) of `module`, where import ran lines 2 (a
    /// class field) and 6 (`make`, called at module level) and test_b ran
    /// line 4 (a method body).
    fn import_time_hash(module: &str) -> String {
        let files = r#""mod.py": {"contexts": {
            "2": ["tests/t.py|collect"], "6": ["tests/t.py|collect"],
            "7": ["tests/t.py|collect"], "4": ["tests/t.py::test_b|run"],
            "9": ["tests/t.py::test_a|run"]}}"#;
        let [h] = hashes(module, "", files, [9]);
        h
    }

    const IMPORT_TIME: &str = "class Cfg:\n    LIMIT = 1\n    def get(self):\n        return 1\ndef make():\n    return 1\nAPP = make()\ndef bar():\n    return Cfg.LIMIT + APP\n";

    #[test]
    fn sees_code_that_ran_at_import() {
        let bar = import_time_hash(IMPORT_TIME);
        // A class field: runs at import, shapes what bar reads.
        assert_ne!(
            bar,
            import_time_hash(&IMPORT_TIME.replace("LIMIT = 1", "LIMIT = 2"))
        );
        // A function called at module level: `APP` is what bar reads.
        let make = IMPORT_TIME.replace("def make():\n    return 1", "def make():\n    return 2");
        assert_ne!(bar, import_time_hash(&make));
        // A method body bar's test never ran stays out of it.
        let get = IMPORT_TIME.replace(
            "def get(self):\n        return 1",
            "def get(self):\n        return 2",
        );
        assert_eq!(bar, import_time_hash(&get));
    }

    /// A run on one folder and a run on the whole project share verdicts:
    /// `util.py`, measured but credited to no test (say, a conftest imported
    /// it), counts whether or not the run mutates it.
    #[test]
    fn identity_does_not_depend_on_which_files_the_run_mutates() {
        let tmp = tempfile::tempdir().unwrap();
        let (py, util) = (tmp.path().join("mod.py"), tmp.path().join("util.py"));
        std::fs::write(&py, MOD).unwrap();
        std::fs::write(&util, UTIL).unwrap();
        let cov_path = tmp.path().join("coverage.json");
        std::fs::write(
            &cov_path,
            r#"{"files": {"util.py": {"contexts": {}},
                "mod.py": {"contexts": {"3": ["tests/t.py::test_a|run"]}}}}"#,
        )
        .unwrap();
        let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
        let hash = |cov: &CoverageContexts, mutated: &[&Path]| {
            CovIdentity::build(cov, &[tmp.path().join("tests")], mutated.iter().copied())
                .hash_for(cov, &mutant_at(&py, 3))
                .unwrap()
        };
        let slice = hash(&cov, &[&py]);
        assert_eq!(slice, hash(&cov, &[&py, &util]));
        // Nor on a selection that leaves a file without tests.
        let all = ["tests/t.py::test_a".to_string()].into();
        assert_eq!(slice, hash(&cov.select(&all), &[&py]));

        std::fs::write(&util, format!("LIMIT = 1\n{UTIL}")).unwrap();
        assert_ne!(slice, hash(&cov, &[&py]));
    }

    #[test]
    fn uncovered_mutant_has_no_identity() {
        let files = r#""mod.py": {"contexts": {"3": ["tests/t.py::test_a|run"]}}"#;
        let tmp = tempfile::tempdir().unwrap();
        let py = tmp.path().join("mod.py");
        std::fs::write(&py, MOD).unwrap();
        let cov_path = tmp.path().join("coverage.json");
        std::fs::write(&cov_path, format!(r#"{{"files": {{{files}}}}}"#)).unwrap();
        let cov = CoverageContexts::from_json(&cov_path, tmp.path(), tmp.path()).unwrap();
        let id = CovIdentity::build(&cov, &[tmp.path().join("tests")], [py.as_path()]);
        assert!(id.hash_for(&cov, &mutant_at(&py, 5)).is_none());
    }
}

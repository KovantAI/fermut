//! Guards the shape of `src/`, where clippy has no lint for it: which top-level
//! module may import which, so they can't all grow to depend on each other, and
//! how long a file may get.
//!
//! A text scan, outside comments and `#[cfg(test)]` code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Every top-level module except `cli`, lowest layer first, with the modules
/// it imports. Each may only import modules listed above it. `cli` is the top
/// layer: it may import anything, and nothing may import it.
const LAYERS: &[(&str, &[&str])] = &[
    ("ast_hash", &[]),
    ("emit", &[]),
    ("sync", &[]),
    ("util", &[]),
    ("flaky", &["sync", "util"]),
    ("kill_order", &["util"]),
    ("test_tree", &["util"]),
    ("mutator", &["ast_hash", "util"]),
    ("outcome", &["mutator"]),
    ("llm", &["mutator", "sync", "util"]),
    ("equiv", &["ast_hash", "emit", "llm", "mutator", "util"]),
    ("coverage", &["mutator", "util"]),
    ("config", &["coverage", "mutator", "util"]),
    (
        "filter",
        &[
            "ast_hash", "config", "coverage", "emit", "equiv", "mutator", "outcome", "sync", "util",
        ],
    ),
    ("cov_identity", &["ast_hash", "coverage", "mutator"]),
    (
        "runner",
        &[
            "config",
            "coverage",
            "emit",
            "filter",
            "kill_order",
            "mutator",
            "outcome",
            "sync",
            "util",
        ],
    ),
    (
        "history",
        &["config", "filter", "mutator", "outcome", "runner", "util"],
    ),
    ("ledger", &["mutator", "outcome"]),
    (
        "report",
        &[
            "config", "emit", "filter", "history", "ledger", "mutator", "outcome", "runner", "util",
        ],
    ),
    (
        "subsume",
        &[
            "ast_hash", "coverage", "history", "mutator", "outcome", "report", "util",
        ],
    ),
    ("cache", &["outcome", "runner", "util"]),
    (
        "engine",
        &[
            "ast_hash",
            "cache",
            "config",
            "cov_identity",
            "equiv",
            "filter",
            "flaky",
            "history",
            "kill_order",
            "ledger",
            "mutator",
            "report",
            "runner",
            "subsume",
            "sync",
            "test_tree",
            "util",
        ],
    ),
];

#[test]
fn layers_only_import_downwards() {
    for (i, (module, imports)) in LAYERS.iter().enumerate() {
        for import in *imports {
            assert!(
                LAYERS[..i].iter().any(|(m, _)| m == import),
                "LAYERS lets `{module}` import `{import}`, which isn't listed above it",
            );
        }
    }
}

#[test]
fn modules_import_only_what_layers_allows() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let lib = std::fs::read_to_string(src.join("lib.rs")).unwrap();
    let declared: BTreeSet<&str> = lib
        .lines()
        .filter_map(|l| l.strip_prefix("pub(crate) mod ")?.strip_suffix(';'))
        .collect();
    let listed: BTreeSet<&str> = LAYERS.iter().map(|(m, _)| *m).chain(["cli"]).collect();
    assert_eq!(declared, listed, "modules in lib.rs vs LAYERS (plus `cli`)");

    // (module, import) -> the first place it's imported.
    let mut found: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut problems = Vec::new();
    for file in rust_files(&src) {
        let rel = file.strip_prefix(&src).unwrap().with_extension("");
        let mut path: Vec<&str> = rel.iter().map(|p| p.to_str().unwrap()).collect();
        // `lib.rs` and `main.rs` are the crate root; `tests.rs` is test code.
        if matches!(path[..], ["lib" | "main"] | ["cli", ..]) || path.last() == Some(&"tests") {
            continue;
        }
        if path.last() == Some(&"mod") {
            path.pop();
        }
        let source = std::fs::read_to_string(&file).unwrap();
        for (line, import) in imports(&source, path.len()) {
            let at = format!("src/{}.rs:{line}", rel.display());
            if declared.contains(import.as_str()) {
                if import != path[0] {
                    found.entry((path[0].to_owned(), import)).or_insert(at);
                }
            } else if !import.starts_with(|c: char| c.is_ascii_uppercase()) {
                problems.push(format!(
                    "{at}: write the path out as `crate::<module>::...`, so this test can read it"
                ));
            }
        }
    }

    let allowed: BTreeSet<(String, String)> = LAYERS
        .iter()
        .flat_map(|(m, imports)| imports.iter().map(move |i| (*m, *i)))
        .map(|(m, i)| (m.to_owned(), i.to_owned()))
        .collect();
    for ((module, import), at) in &found {
        if !allowed.contains(&(module.clone(), import.clone())) {
            problems.push(format!(
                "{at}: `{module}` may not import `{import}`. Move the shared code to a lower \
                 module; if the import points down, add it to LAYERS"
            ));
        }
    }
    for (module, import) in &allowed {
        if !found.contains_key(&(module.clone(), import.clone())) {
            problems.push(format!(
                "`{module}` no longer imports `{import}`: remove it from LAYERS"
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n"));
}

/// Most lines of code a file in `src/` may have, tests not counted.
const MAX_LINES: usize = 800;

/// Files over [`MAX_LINES`], each with its own limit. They do one job each, so
/// splitting them would only spread it out. Lower a limit when the file shrinks.
const LONG_FILES: &[(&str, usize)] = &[
    ("mutator/visitor.rs", 950),
    ("runner/pytest.rs", 850),
    ("runner/schema.rs", 950),
];

#[test]
fn the_crate_map_lists_every_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();

    let lib = read("src/lib.rs");
    let modules: BTreeSet<&str> = lib
        .lines()
        .filter_map(|l| l.split_once("mod ")?.1.strip_suffix(';'))
        .collect();
    assert!(modules.contains("engine"), "found no modules in src/lib.rs");

    // The names in backticks in the first column of the table.
    let page = read("docs/reference/internals/index.md");
    let map = page.split_once("## Crate map").unwrap().1;
    let map = map.split_once("\n## ").unwrap().0;
    let listed: BTreeSet<&str> = map
        .lines()
        .filter_map(|l| l.strip_prefix("| `")?.split(" | ").next())
        .flat_map(|cell| cell.split(['`', ',', ' ']))
        .filter(|name| !name.is_empty())
        .collect();

    assert_eq!(
        listed, modules,
        "the crate map in docs/reference/internals/index.md (left) and \
         src/lib.rs (right) list different modules"
    );
}

#[test]
fn files_stay_under_the_line_limit() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (file, _) in LONG_FILES {
        assert!(
            src.join(file).exists(),
            "src/{file} is gone: remove it from LONG_FILES"
        );
    }
    let mut problems = Vec::new();
    for file in rust_files(&src) {
        if file.file_name().unwrap() == "tests.rs" {
            continue;
        }
        let rel = file.strip_prefix(&src).unwrap();
        let long = LONG_FILES.iter().find(|(f, _)| Path::new(f) == rel);
        let limit = long.map_or(MAX_LINES, |(_, limit)| *limit);
        let lines = code_lines(&std::fs::read_to_string(&file).unwrap()).len();
        if lines > limit {
            problems.push(format!(
                "src/{}: {lines} lines of code, limit {limit}. Split it by job",
                rel.display()
            ));
        } else if long.is_some() && lines <= MAX_LINES {
            problems.push(format!(
                "src/{}: {lines} lines of code, no exception needed: remove it from LONG_FILES",
                rel.display()
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n"));
}

#[test]
fn the_scan_skips_comments_and_test_code() {
    let source = r#"
use crate::config::Config; // not crate::comment
//! [`crate::doc`]
#[cfg(test)]
use crate::test_import;
#[cfg(test)]
#[allow(dead_code)]
pub fn helper(
    a: u8,
) {
    crate::test_helper();
}
fn f() { crate::cache::a(crate::util::b()); $crate::mac!(); mycrate::x(); }
use crate::{grouped, other};
use super::super::up;
#[cfg(test)]
mod tests {
    use crate::test_module;
}
"#;
    let got = |depth| -> Vec<String> { imports(source, depth).into_iter().map(|i| i.1).collect() };
    assert_eq!(got(3), ["config", "cache", "util", ""]);
    assert_eq!(got(2), ["config", "cache", "util", "", "super"]);
}

/// The lines of `source` that hold code, with their line numbers: no blank
/// lines, comment lines or `#[cfg(test)]` items.
fn code_lines(source: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut lines = source.lines().enumerate();
    while let Some((n, line)) = lines.next() {
        let code = line.trim_start();
        if code.is_empty() || code.starts_with("//") {
            continue;
        }
        if !(code.starts_with("#[cfg(test)]") || code.starts_with("#[cfg(all(test")) {
            out.push((n + 1, code));
            continue;
        }
        let indent = line.len() - code.len();
        // Skip the item: up to the first line at its own indent that ends one.
        for (_, l) in lines.by_ref() {
            let item = l.trim_start();
            if l.len() - item.len() != indent || item.starts_with(['#', '/']) {
                continue;
            }
            // Test modules come last in a file (clippy checks), and a string
            // in one can hold a line that looks like its end.
            if item.contains("mod ") && item.ends_with('{') {
                return out;
            }
            if item.ends_with(['}', ';', ',']) {
                break;
            }
        }
    }
    out
}

/// The name after each `crate::` in `source`, with its line number. Empty for
/// a grouped or glob import, and `super` for a `super::` chain long enough to
/// reach the crate root from a module `depth` levels below it.
fn imports(source: &str, depth: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in code_lines(source) {
        let code = line.split(" //").next().unwrap();
        for (i, found) in code.match_indices("crate::") {
            if !code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$') {
                let name = code[i + found.len()..]
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                    .unwrap();
                out.push((n, name.to_owned()));
            }
        }
        if code.contains(&"super::".repeat(depth)) {
            out.push((n, "super".to_owned()));
        }
    }
    out
}

fn rust_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

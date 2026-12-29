//! mutmut → fermut: config table lookup, key mapping, CI scan.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use super::{
    apply_runner_command, as_bool, list_value, normalize_excludes_against_source_root,
    parse_ini_section, path_list, toml_table_to_strings, unquote, Translation,
};

pub(super) fn translate_mutmut(
    project_root: &Path,
    explicit: Option<&Path>,
) -> Result<Translation> {
    let (path, mut table) = match explicit {
        Some(p) => load_table_at(p)?,
        None => find_mutmut_table(project_root)?,
    };
    println!("  source config: {}", path.display());

    let mut out = Translation::default();
    resolve_renamed_keys(&mut table, &mut out);
    for (key, value) in &table {
        translate_mutmut_key(key, value, &mut out);
    }
    normalize_excludes_against_source_root(&mut out);
    out.notes.push(
        "comparing against mutmut's numbers? run the first fermut pass with `--parity` (or `parity = true`): it adds operators covering ~99% of the lines mutmut mutates.".into(),
    );
    scan_mutmut_ci(project_root, &mut out.notes);
    Ok(out)
}

/// When both spellings of the source key are set, keep `source_paths` (mutmut 3
/// reads only that one) unless it is empty, and drop the other from `table`,
/// reporting any path that is lost. `tests_dir` and the test selection don't
/// conflict: mutmut 3 runs both, so both end up in `tests`.
fn resolve_renamed_keys(table: &mut BTreeMap<String, String>, out: &mut Translation) {
    let find = |name: &str| table.keys().find(|k| k.replace('-', "_") == name).cloned();
    let (Some(old), Some(new)) = (find("paths_to_mutate"), find("source_paths")) else {
        return;
    };
    let new_paths = path_list(&table[&new]);
    if new_paths.is_empty() {
        table.remove(&new);
        return;
    }
    let raw = table.remove(&old).unwrap_or_default();
    if path_list(&raw).iter().any(|p| !new_paths.contains(p)) {
        out.unmapped.push((
            old,
            format!("conflicts with `{new}`, which was used instead (dropped value was `{raw}`; mutmut 3 reads only `source_paths`). Check the result."),
        ));
    }
}

/// mutmut CLI invocations → fermut. First match wins, so subcommands
/// precede bare `mutmut`. Mirrors the CLI table in `migrate-from-mutmut.md`.
const MUTMUT_CI_TRANSLATIONS: &[(&str, &str)] = &[
    (
        "export-cicd-stats",
        "`fermut run --json out.json`; read `.summary` (jq recipe in the migrate guide)",
    ),
    (
        "mutmut-cicd-stats.json",
        "read `.summary` of `fermut run --json out.json` (jq recipe in the migrate guide)",
    ),
    ("print-time-estimates", "`fermut list` (no time estimate)"),
    ("tests-for-mutant", "`fermut explain <id>`"),
    ("results", "`fermut results`"),
    ("browse", "`fermut show` or `fermut dashboard`"),
    ("apply", "`fermut show <id> --apply`"),
    ("show", "`fermut show <id>`"),
    ("badge", "`fermut badge`"),
    ("html", "`fermut run --html out.html`"),
    ("junitxml", "`fermut run --junit out.xml`"),
    (
        "--max-children",
        "`fermut run --jobs N` (`--max-children` → `--jobs`)",
    ),
    (
        "run",
        "`fermut run` (`--shard i/n` to split across CI jobs)",
    ),
    (
        "mutmut",
        "mutmut reference: see the migrate guide's CLI table",
    ),
];

/// Report (never rewrite) lines in CI/automation files that still call
/// mutmut or ignore its `mutants/` dir, each with its fermut translation.
pub(super) fn scan_mutmut_ci(project_root: &Path, notes: &mut Vec<String>) {
    let mut files: Vec<PathBuf> = [
        "tox.ini",
        "noxfile.py",
        "Makefile",
        ".pre-commit-config.yaml",
        ".gitlab-ci.yml",
        ".gitignore",
    ]
    .iter()
    .map(|f| project_root.join(f))
    .collect();
    if let Ok(rd) = fs::read_dir(project_root.join(".github/workflows")) {
        let mut wf: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| matches!(p.extension().and_then(OsStr::to_str), Some("yml" | "yaml")))
            .collect();
        wf.sort();
        files.extend(wf);
    }
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let rel = path.strip_prefix(project_root).unwrap_or(&path).display();
        let gitignore = path.file_name() == Some(OsStr::new(".gitignore"));
        for (i, line) in text.lines().enumerate() {
            let t = line.trim();
            let hint = if gitignore {
                matches!(t, "mutants" | "mutants/" | "/mutants" | "/mutants/").then_some(
                    "fermut writes to `.fermut/`; ignore that instead of (or beside) `mutants/`",
                )
            } else if t.contains("mutmut") {
                MUTMUT_CI_TRANSLATIONS
                    .iter()
                    .find(|(needle, _)| t.contains(needle))
                    .map(|(_, to)| *to)
            } else {
                None
            };
            if let Some(hint) = hint {
                notes.push(format!("{rel}:{}: `{t}` → {hint}", i + 1));
            }
        }
    }
}

/// mutmut config can live in three places:
///   1. `pyproject.toml` under `[tool.mutmut]`
///   2. `setup.cfg` under `[mutmut]` (INI)
///   3. an explicit file passed via `--config`
///
/// (1) and (3) are TOML; (2) is INI. We return a normalized
/// `BTreeMap<String, String>` of raw values for downstream key handling.
pub(super) fn find_mutmut_table(
    project_root: &Path,
) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let pyproject = project_root.join("pyproject.toml");
    if pyproject.is_file() {
        let text = fs::read_to_string(&pyproject)
            .with_context(|| format!("reading {}", pyproject.display()))?;
        let root: toml::Value =
            toml::from_str(&text).with_context(|| format!("parsing {}", pyproject.display()))?;
        if let Some(tbl) = root
            .get("tool")
            .and_then(|t| t.get("mutmut"))
            .and_then(|m| m.as_table())
        {
            return Ok((pyproject, toml_table_to_strings(tbl)));
        }
    }
    let setup_cfg = project_root.join("setup.cfg");
    if setup_cfg.is_file() {
        let text = fs::read_to_string(&setup_cfg)
            .with_context(|| format!("reading {}", setup_cfg.display()))?;
        if let Some(tbl) = parse_ini_section(&text, "mutmut") {
            return Ok((setup_cfg, tbl));
        }
    }
    Err(anyhow!(
        "no mutmut config found at {} (looked for [tool.mutmut] in pyproject.toml and [mutmut] in setup.cfg). Pass --config <path> to override.",
        project_root.display()
    ))
}

pub(super) fn load_table_at(path: &Path) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    // Try TOML first, then INI [mutmut] / [cosmic-ray].
    if let Ok(tbl) = toml::from_str::<toml::Table>(&text) {
        // If the file is itself a single [tool.mutmut]-style nested table, dig.
        // Only `[tool.mutmut]` — never silently read `[tool.fermut]`, which
        // would feed valid fermut keys back through translate_mutmut_key and
        // emit every one as "unknown mutmut key".
        if let Some(inner) = tbl
            .get("tool")
            .and_then(|t| t.get("mutmut"))
            .and_then(|x| x.as_table())
        {
            return Ok((path.to_path_buf(), toml_table_to_strings(inner)));
        }
        return Ok((path.to_path_buf(), toml_table_to_strings(&tbl)));
    }
    if let Some(tbl) = parse_ini_section(&text, "mutmut") {
        return Ok((path.to_path_buf(), tbl));
    }
    Err(anyhow!("could not parse {} as TOML or INI", path.display()))
}

pub(super) fn translate_mutmut_key(key: &str, raw: &str, out: &mut Translation) {
    // mutmut tolerates both underscored and hyphenated forms in some
    // tools that wrap it. Normalize for matching but preserve the
    // original spelling in the unmapped report.
    let norm = key.replace('-', "_");
    match norm.as_str() {
        "paths_to_mutate" | "source_paths" => {
            // An unusable value leaves the other spelling of the key in place.
            let roots = path_list(raw);
            if !roots.is_empty() {
                out.config.source_root = roots;
            }
        }
        // `tests_dir` is a string in 2.x and a list in 3.x.
        "tests_dir" | "pytest_add_cli_args_test_selection" => {
            // The selection is one item per line in `setup.cfg`, so a comma
            // belongs to its item; only `tests_dir` can be `a, b`.
            let entries = match list_value(raw) {
                Some(items) if norm != "tests_dir" => {
                    items.into_iter().map(PathBuf::from).collect()
                }
                _ => path_list(raw),
            };
            // `--ignore=dir` holds its own value: a pytest arg wherever it is.
            let (whole, entries): (Vec<_>, Vec<_>) = entries.into_iter().partition(|p| {
                let s = p.to_string_lossy();
                s.starts_with("--") && s.contains('=')
            });
            let whole = whole.iter().map(|p| p.display().to_string());
            out.config.pytest_args.extend(whole);
            // Other options may follow the paths (`-m unit`); their values
            // can't be told from paths, so everything from the first one on is
            // left to the user. So are node ids: `tests` takes files.
            let is_option = |p: &PathBuf| p.to_string_lossy().starts_with('-');
            let end = entries.iter().position(is_option).unwrap_or(entries.len());
            let (paths, options) = entries.split_at(end);
            let is_node_id = |p: &&PathBuf| p.to_string_lossy().contains("::");
            let (ids, paths): (Vec<_>, Vec<_>) = paths.iter().partition(is_node_id);
            for p in paths {
                if !out.config.tests.contains(p) {
                    out.config.tests.push(p.clone());
                }
            }
            let rest: Vec<String> = ids
                .into_iter()
                .chain(options)
                .map(|p| p.display().to_string())
                .collect();
            if !rest.is_empty() {
                out.unmapped.push((
                    key.into(),
                    format!(
                        "`{}` left out: `tests` takes directories and files. Put pytest options in `pytest_args`.",
                        rest.join(" ")
                    ),
                ));
            }
        }
        "pytest_add_cli_args" => match list_value(raw) {
            Some(args) => out.config.pytest_args.extend(args),
            None => out.unmapped.push((
                key.into(),
                format!(
                    "could not parse `pytest_add_cli_args` value `{raw}`; expected a list of strings. Manual review."
                ),
            )),
        },
        "runner" => {
            apply_runner_command(&unquote(raw), key, out);
        }
        "use_coverage" | "mutate_only_covered_lines" => {
            if as_bool(raw) == Some(true) {
                out.config.coverage = Some(PathBuf::from(".coverage"));
            }
        }
        // Known mutmut keys without an equivalent — surface them so the
        // user knows what we dropped, with the *original* hyphen/underscore
        // spelling preserved.
        "do_not_mutate" => match list_value(raw) {
            Some(globs) => out.config.exclude.extend(globs),
            None => out.unmapped.push((
                key.into(),
                format!("expected a list of globs, got `{raw}`. Move them to `exclude` by hand."),
            )),
        },
        "do_not_mutate_patterns" => match list_value(raw) {
            Some(pats) => out.config.ignore_patterns.extend(pats),
            None => out.unmapped.push((
                key.into(),
                format!("expected a list of regexes, got `{raw}`. Move them to `ignore_patterns` by hand."),
            )),
        },
        "only_mutate" => match list_value(raw) {
            Some(globs) => out.config.include.extend(globs),
            None => out.unmapped.push((
                key.into(),
                format!("expected a list of globs, got `{raw}`. Move them to `include` by hand."),
            )),
        },
        "backup" => out.unmapped.push((
            key.into(),
            "fermut writes per-worker mirrors; nothing to back up. Drop this key.".into(),
        )),
        "dict_synonyms" => out.unmapped.push((
            key.into(),
            "fermut matches names syntactically; no synonym table. Manual review.".into(),
        )),
        "also_copy" => out.unmapped.push((
            key.into(),
            "fermut copies the source tree into each worker mirror automatically. Drop this key."
                .into(),
        )),
        "pre_mutation" | "post_mutation" => out.unmapped.push((
            key.into(),
            "fermut has no per-mutant hook. Fold into test setup or pytest plugin args.".into(),
        )),
        "simple_output" => out.unmapped.push((
            key.into(),
            "use `--format json` for machine output, or default human output.".into(),
        )),
        "timeout_multiplier" | "timeout_constant" => out.unmapped.push((
            key.into(),
            format!(
                "value was `{raw}`. mutmut times each mutant out at (its tests' estimated time + timeout_constant) × timeout_multiplier; fermut uses whole-baseline × `timeout_factor` + 5 s (default factor 3). Not translated: set `timeout_factor` only if the default times out too early or late."
            ),
        )),
        "max_stack_depth" => out.unmapped.push((
            key.into(),
            "no equivalent: fermut selects tests per mutated line from coverage, not by call-stack depth. Drop this key.".into(),
        )),
        "debug" | "use_setproctitle" => out.unmapped.push((
            key.into(),
            "mutmut process/log setting; no fermut equivalent. Drop this key.".into(),
        )),
        "mypy" | "type_check_command" => out.unmapped.push((
            key.into(),
            "replaced by the built-in `ty` filter (on by default; `--no-ty-filter` to disable)."
                .into(),
        )),
        _ => out.unmapped.push((
            key.into(),
            format!("unknown mutmut key — value was `{raw}`. Manual review."),
        )),
    }
}

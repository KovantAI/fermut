//! `fermut migrate` — translate mutmut / cosmic-ray configs into a starter
//! `[tool.fermut]` and (for mutmut) rewrite `# pragma: no mutate` markers
//! to `# fermut: ignore`.
//!
//! The translator is intentionally narrow. mutmut and cosmic-ray both have
//! knobs without a fermut equivalent (celery, pre/post-mutation hooks,
//! `dict_synonyms`, interceptors). For every key it can't map, the migrator
//! prints a "manual review" line so the user sees what didn't translate
//! rather than silently dropping it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use walkdir::WalkDir;

use super::init;

/// CLI inputs. Mirror of the `Cmd::Migrate` clap arm in `cli/mod.rs`.
#[derive(Debug, Clone)]
pub struct MigrateOpts {
    pub source: MigrateSource,
    pub path: PathBuf,
    /// Override the source config file. Defaults: `pyproject.toml` /
    /// `setup.cfg` for mutmut, `cosmic-ray.toml` for cosmic-ray.
    pub config: Option<PathBuf>,
    pub pyproject: bool,
    pub force: bool,
    pub dry_run: bool,
    pub no_pragma_rewrite: bool,
}

impl From<MigrateArgs> for MigrateOpts {
    fn from(a: MigrateArgs) -> Self {
        let MigrateArgs {
            from,
            path,
            config,
            pyproject,
            force,
            dry_run,
            no_pragma_rewrite,
        } = a;
        MigrateOpts {
            source: from.into(),
            path,
            config,
            pyproject,
            force,
            dry_run,
            no_pragma_rewrite,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MigrateSource {
    Mutmut,
    CosmicRay,
}

impl MigrateSource {
    fn label(self) -> &'static str {
        match self {
            Self::Mutmut => "mutmut",
            Self::CosmicRay => "cosmic-ray",
        }
    }
}

/// What a translator returns: a partial fermut config + everything it
/// couldn't map, with the original `key = value` text preserved for the
/// "manual review" report.
#[derive(Debug, Default)]
struct Translation {
    config: FermutConfig,
    /// `(key, reason)` pairs. Reason is a short hint shown to the user.
    unmapped: Vec<(String, String)>,
    /// Notes that aren't tied to a specific key (e.g. "celery distributor —
    /// use --shard in CI").
    notes: Vec<String>,
}

/// Subset of fermut's TOML schema this migrator can populate. Anything not
/// in here is left out of the rendered config (so the user falls back to
/// fermut defaults, which is usually what they want).
#[derive(Debug, Default)]
struct FermutConfig {
    source_root: Option<PathBuf>,
    tests: Option<PathBuf>,
    runner: Option<&'static str>,
    pytest_args: Vec<String>,
    timeout: Option<u64>,
    coverage: Option<PathBuf>,
    isolation: Option<&'static str>,
    /// Glob patterns relative to `source_root`. Populated from cosmic-ray
    /// `excluded-modules` and mutmut `do_not_mutate` (normalized via
    /// [`normalize_excludes_against_source_root`]).
    exclude: Vec<String>,
    /// Line regexes. Populated from mutmut `do_not_mutate_patterns`.
    ignore_patterns: Vec<String>,
}

pub fn migrate(opts: MigrateOpts) -> Result<()> {
    let project_root = init::find_project_root(&opts.path);

    println!("fermut migrate — source: {}", opts.source.label());
    println!("  project root : {}", project_root.display());

    let translation = match opts.source {
        MigrateSource::Mutmut => translate_mutmut(&project_root, opts.config.as_deref())?,
        MigrateSource::CosmicRay => translate_cosmic_ray(&project_root, opts.config.as_deref())?,
    };
    if translation.config.is_empty() {
        println!(
            "  (no recognized {} keys found; emitting an empty [tool.fermut] starter)",
            opts.source.label()
        );
    }
    println!();

    let body = render_fermut_body(&translation.config);
    let target = if opts.pyproject {
        project_root.join("pyproject.toml")
    } else {
        project_root.join("fermut.toml")
    };

    if opts.dry_run {
        println!("--dry-run: would write to {}:\n", target.display());
        if opts.pyproject {
            println!("[tool.fermut]");
        }
        print!("{}", body);
        println!();
    } else {
        init::write_config(&target, &body, opts.pyproject, opts.force)?;
        println!("wrote {}", target.display());
    }

    // Pragma rewrite — mutmut only. cosmic-ray has no inline marker
    // convention; its closest analogue is `excluded-modules`, which the
    // cosmic-ray translator auto-maps to the generated `exclude` key.
    if matches!(opts.source, MigrateSource::Mutmut) && !opts.no_pragma_rewrite {
        let scan_root = translation
            .config
            .source_root
            .clone()
            .map(|p| {
                if p.is_absolute() {
                    p
                } else {
                    project_root.join(p)
                }
            })
            .unwrap_or_else(|| project_root.clone());
        let touched = rewrite_pragmas(&scan_root, opts.dry_run)?;
        if touched.is_empty() {
            println!(
                "\npragma rewrite: no `# pragma: no mutate` markers found under {}.",
                scan_root.display()
            );
        } else {
            println!(
                "\npragma rewrite: {} file(s) {}:",
                touched.len(),
                if opts.dry_run {
                    "would change"
                } else {
                    "rewritten"
                }
            );
            for (p, n) in &touched {
                println!(
                    "  {} ({} marker{})",
                    p.display(),
                    n,
                    if *n == 1 { "" } else { "s" }
                );
            }
        }
    }

    if !translation.unmapped.is_empty() || !translation.notes.is_empty() {
        println!("\nmanual review — these did not translate:");
        for (k, why) in &translation.unmapped {
            println!("  - {k}: {why}");
        }
        for n in &translation.notes {
            println!("  - {n}");
        }
    }

    println!("\nnext steps:");
    println!("  - review the generated config, then: fermut doctor");
    println!("  - smoke test:  fermut list");
    println!("  - first run :  fermut run");

    Ok(())
}

// ---------------------------------------------------------------------------
// mutmut
// ---------------------------------------------------------------------------

fn translate_mutmut(project_root: &Path, explicit: Option<&Path>) -> Result<Translation> {
    let (path, table) = match explicit {
        Some(p) => load_table_at(p)?,
        None => find_mutmut_table(project_root)?,
    };
    println!("  source config: {}", path.display());

    let mut out = Translation::default();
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
    ("apply", "no equivalent: `fermut show <id>` prints the diff"),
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
fn scan_mutmut_ci(project_root: &Path, notes: &mut Vec<String>) {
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
fn find_mutmut_table(project_root: &Path) -> Result<(PathBuf, BTreeMap<String, String>)> {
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

fn load_table_at(path: &Path) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    // Try TOML first, then INI [mutmut] / [cosmic-ray].
    if let Ok(value) = toml::from_str::<toml::Value>(&text) {
        if let Some(tbl) = value.as_table() {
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
            return Ok((path.to_path_buf(), toml_table_to_strings(tbl)));
        }
    }
    if let Some(tbl) = parse_ini_section(&text, "mutmut") {
        return Ok((path.to_path_buf(), tbl));
    }
    Err(anyhow!("could not parse {} as TOML or INI", path.display()))
}

fn translate_mutmut_key(key: &str, raw: &str, out: &mut Translation) {
    // mutmut tolerates both underscored and hyphenated forms in some
    // tools that wrap it. Normalize for matching but preserve the
    // original spelling in the unmapped report.
    let norm = key.replace('-', "_");
    match norm.as_str() {
        "paths_to_mutate" | "source_paths" => {
            // Accept "src/", "src/, lib/", or a TOML list rendered as `["src/"]`.
            // Pick the first non-empty path; the rest are surfaced as a note.
            if let Some(p) = take_single_path(
                raw,
                key,
                "fermut takes one source root — run fermut once per extra root (`fermut run <root> --json <root>.json`) if you need them mutated too; give each run its own `--json` report so the per-root results stay separate.",
                out,
            ) {
                out.config.source_root = Some(p);
            }
        }
        "tests_dir" => {
            out.config.tests = Some(PathBuf::from(unquote(raw)));
        }
        "pytest_add_cli_args_test_selection" => {
            if let Some(p) = take_single_path(
                raw,
                key,
                "fermut takes one tests path — append the rest to `pytest_args` if you need them on the pytest command line.",
                out,
            ) {
                out.config.tests = Some(p);
            }
        }
        "pytest_add_cli_args" => match parse_string_list(raw) {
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
        "do_not_mutate" => match parse_string_list(raw) {
            Some(globs) => out.config.exclude.extend(globs),
            None => out.unmapped.push((
                key.into(),
                format!("expected a list of globs, got `{raw}`. Move them to `exclude` by hand."),
            )),
        },
        "do_not_mutate_patterns" => match parse_string_list(raw) {
            Some(pats) => out.config.ignore_patterns.extend(pats),
            None => out.unmapped.push((
                key.into(),
                format!("expected a list of regexes, got `{raw}`. Move them to `ignore_patterns` by hand."),
            )),
        },
        "only_mutate" => out.unmapped.push((
            key.into(),
            format!("fermut has no include list (value was `{raw}`); narrow `source_root` or list the rest in `exclude`."),
        )),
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

// ---------------------------------------------------------------------------
// cosmic-ray
// ---------------------------------------------------------------------------

fn translate_cosmic_ray(project_root: &Path, explicit: Option<&Path>) -> Result<Translation> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => {
            let candidate = project_root.join("cosmic-ray.toml");
            if !candidate.is_file() {
                return Err(anyhow!(
                    "no cosmic-ray.toml under {}. Pass --config <path> to override.",
                    project_root.display()
                ));
            }
            candidate
        }
    };
    println!("  source config: {}", path.display());

    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let root: toml::Value =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;

    // cosmic-ray uses a top-level `[cosmic-ray]` table plus nested
    // `[cosmic-ray.distributor]`, `[cosmic-ray.execution-engine]`, etc.
    let cr = root
        .get("cosmic-ray")
        .and_then(|x| x.as_table())
        .ok_or_else(|| {
            anyhow!(
                "{} has no [cosmic-ray] table; this doesn't look like a cosmic-ray config.",
                path.display()
            )
        })?;

    let mut out = Translation::default();
    for (key, value) in cr {
        translate_cosmic_ray_key(key, value, &mut out);
    }
    // cosmic-ray `excluded-modules` patterns are project-root-relative
    // (matched against the same path space as `module-path`). fermut
    // `exclude` patterns are `source_root`-relative. Reconcile after both
    // keys have landed so order in the source TOML doesn't matter.
    normalize_excludes_against_source_root(&mut out);
    Ok(out)
}

/// Strip the `source_root` prefix from every pending exclude pattern.
/// Patterns that don't sit under `source_root` (or that contain a glob
/// segment in the prefix area) are left verbatim and surfaced as a note,
/// because fermut would otherwise silently fail to match them.
fn normalize_excludes_against_source_root(out: &mut Translation) {
    let Some(root) = out.config.source_root.clone() else {
        return;
    };
    let prefix = root.to_string_lossy().trim_end_matches('/').to_string();
    if prefix.is_empty() {
        return;
    }
    let mut warnings: Vec<String> = Vec::new();
    for pat in &mut out.config.exclude {
        if let Some(rest) = pat.strip_prefix(&format!("{prefix}/")) {
            *pat = rest.to_string();
        } else if pat == &prefix {
            // Pattern matches source_root itself — meaningless under fermut's
            // collection root (would exclude everything). Surface it.
            warnings.push(format!(
                "exclude pattern `{pat}` equals source_root; review manually."
            ));
        } else if !pat.starts_with(&prefix) {
            warnings.push(format!(
                "exclude pattern `{pat}` does not sit under source_root `{prefix}/`; kept verbatim. Review if it still matches what you intended."
            ));
        }
    }
    out.notes.extend(warnings);
}

fn translate_cosmic_ray_key(key: &str, value: &toml::Value, out: &mut Translation) {
    match key {
        "module-path" | "module_path" => {
            if let Some(s) = value.as_str() {
                out.config.source_root = Some(PathBuf::from(s));
            }
        }
        "timeout" => {
            // cosmic-ray timeouts are floats (seconds). Round up to whole seconds.
            if let Some(f) = value.as_float() {
                out.config.timeout = Some(f.ceil() as u64);
            } else if let Some(i) = value.as_integer() {
                out.config.timeout = Some(i.max(0) as u64);
            }
        }
        "test-command" | "test_command" => {
            if let Some(s) = value.as_str() {
                apply_runner_command(s, key, out);
            }
        }
        "excluded-modules" | "excluded_modules" => {
            // cosmic-ray accepts a single string or an array; collect both
            // shapes. Patterns are stored verbatim here and normalized
            // against `source_root` after the full table has been walked
            // (see `normalize_excludes_against_source_root`).
            if let Some(arr) = value.as_array() {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        out.config.exclude.push(s.to_string());
                    }
                }
            } else if let Some(s) = value.as_str() {
                out.config.exclude.push(s.to_string());
            }
        }
        "python-version" | "python_version" => {
            out.unmapped.push((
                key.into(),
                "fermut autodetects the active interpreter; no per-config override.".into(),
            ));
        }
        "distributor" => {
            let name = value
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("(unset)");
            match name {
                "local" => out.notes.push(
                    "distributor = local — fermut runs locally by default; no equivalent needed."
                        .into(),
                ),
                _ => out.notes.push(format!(
                    "distributor = `{name}` (e.g. http/celery) — replace with `--shard i/n` in a CI matrix. See Integrations → Sharded full sweep."
                )),
            }
        }
        "execution-engine" | "execution_engine" => {
            let name = value
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("(unset)");
            if name == "celery4" || name == "celery" {
                out.notes.push(
                    "execution-engine = celery — fermut has no broker; use `--shard` for matrix parallelism.".into(),
                );
            } else if name == "local" {
                out.notes
                    .push("execution-engine = local — fermut runs locally by default.".into());
            } else {
                out.notes.push(format!(
                    "execution-engine = `{name}` — manual review; fermut has no celery/http engine analogue."
                ));
            }
        }
        "cloning" => {
            let method = value
                .get("method")
                .and_then(|m| m.as_str())
                .unwrap_or("copy");
            out.config.isolation = Some(match method {
                "copy" => "copy",
                "symlink" | "hardlink" => "hardlink",
                _ => "auto",
            });
        }
        "interceptors" => {
            out.unmapped.push((
                key.into(),
                "no `spor`/interceptor analogue. Use `# fermut: ignore` markers or `--skip-ops`."
                    .into(),
            ));
        }
        "badge" => {
            out.unmapped.push((
                key.into(),
                "set per run, not in config: `fermut badge --label <TEXT>` writes a Shields endpoint badge.".into(),
            ));
        }
        other => out.unmapped.push((
            other.into(),
            format!(
                "unrecognized [cosmic-ray] key — value was `{}`. Manual review.",
                value
            ),
        )),
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

impl FermutConfig {
    fn is_empty(&self) -> bool {
        self.source_root.is_none()
            && self.tests.is_none()
            && self.runner.is_none()
            && self.pytest_args.is_empty()
            && self.timeout.is_none()
            && self.coverage.is_none()
            && self.isolation.is_none()
            && self.exclude.is_empty()
            && self.ignore_patterns.is_empty()
    }
}

/// Parse a config value that fermut treats as a *single* path but the source
/// tool may express as several ("src/, lib/" or a TOML list). Returns the
/// first path, and when extra entries were present pushes a note joining
/// `key`/`raw` with `on_extra` (the tool-specific fallback advice) so nothing
/// is silently dropped.
fn take_single_path(
    raw: &str,
    key: &str,
    on_extra: &str,
    out: &mut Translation,
) -> Option<PathBuf> {
    let first = first_path(raw);
    if extra_paths_present(raw) {
        out.notes
            .push(format!("`{key}` had multiple entries ({raw}); {on_extra}"));
    }
    first
}

/// Parse a shell-style runner command (`"python -m pytest -x -q"`) into
/// `runner` + `pytest_args`. When neither pytest nor unittest is recognized,
/// push an unmapped entry under `source_key` so the command surfaces under
/// "manual review" instead of being silently dropped.
fn apply_runner_command(cmd: &str, source_key: &str, out: &mut Translation) {
    let trimmed = cmd.trim().trim_matches('"');
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let lower: Vec<String> = parts.iter().map(|s| s.to_ascii_lowercase()).collect();

    // Find the first token that names a test runner.
    let (kind, idx) = if let Some(i) = lower.iter().position(|t| t.ends_with("pytest")) {
        ("pytest", i)
    } else if let Some(i) = lower.iter().position(|t| t == "unittest") {
        ("unittest", i)
    } else {
        out.unmapped.push((
            source_key.into(),
            format!(
                "unrecognized runner `{trimmed}` — fermut only knows pytest and unittest. Set `runner` + `pytest_args` manually if applicable."
            ),
        ));
        return;
    };
    out.config.runner = Some(kind);
    // Pass through everything *after* the runner token as pytest_args
    // (works for unittest too — args forward to it the same way).
    // `extend` so multiple sources (e.g. mutmut 1.x `runner` plus
    // mutmut 3.x `pytest_add_cli_args` in the same block) compose.
    out.config
        .pytest_args
        .extend(parts[idx + 1..].iter().map(|s| s.to_string()));
}

fn render_fermut_body(c: &FermutConfig) -> String {
    let mut out = String::new();
    if let Some(p) = &c.source_root {
        out.push_str(&format!("source_root = \"{}\"\n", p.display()));
    }
    if let Some(p) = &c.tests {
        out.push_str(&format!("tests = \"{}\"\n", p.display()));
    }
    if let Some(r) = c.runner {
        out.push_str(&format!("runner = \"{r}\"\n"));
    }
    if !c.pytest_args.is_empty() {
        out.push_str("pytest_args = [");
        for (i, a) in c.pytest_args.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(a);
            out.push('"');
        }
        out.push_str("]\n");
    }
    if let Some(t) = c.timeout {
        out.push_str(&format!("timeout = {t}\n"));
    }
    if let Some(p) = &c.coverage {
        out.push_str(&format!("coverage = \"{}\"\n", p.display()));
    }
    if let Some(iso) = c.isolation {
        out.push_str(&format!("isolation = \"{iso}\"\n"));
    }
    if !c.exclude.is_empty() {
        out.push_str("exclude = [");
        for (i, p) in c.exclude.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(p);
            out.push('"');
        }
        out.push_str("]\n");
    }
    if !c.ignore_patterns.is_empty() {
        // Regexes carry backslashes, so escape for a TOML basic string.
        let quoted: Vec<String> = c
            .ignore_patterns
            .iter()
            .map(|p| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect();
        out.push_str(&format!("ignore_patterns = [{}]\n", quoted.join(", ")));
    }
    out
}

/// Rewrite `# pragma: no mutate` → `# fermut: ignore` in every `.py` file
/// under `root`; the mutmut 3 region forms `… block` / `start` / `end` become
/// `# fermut: ignore-block` / `ignore-start` / `ignore-end`. mutmut also
/// honors `no mutate` inside a combined list (`# pragma: no cover, no
/// mutate`); the other items stay a pragma after the marker: `# fermut:
/// ignore  # pragma: no cover`. The marker must lead: a comment runs to the
/// end of the line, and fermut only reads a marker at its start. Returns the list of (path, replacement-count) pairs that
/// changed. In `--dry-run` the files are not written.
fn rewrite_pragmas(root: &Path, dry_run: bool) -> Result<Vec<(PathBuf, usize)>> {
    // `pre` / `post`: the other comma-separated pragma items around `no mutate`.
    let pragma = regex::Regex::new(
        r"# pragma:[ \t]*(?P<pre>(?:[^#\n,]*,[ \t]*)*)no mutate(?:[: \t]+(?P<form>block|start|end)\b)?(?P<post>(?:[ \t]*,[^#\n,]*)*)",
    )
    .expect("static regex");
    let mut touched = Vec::new();
    if !root.exists() {
        return Ok(touched);
    }
    for entry in WalkDir::new(root)
        .into_iter()
        // Skip hidden subdirs (e.g. `.venv`, `.git`) but never reject the
        // walk root itself — tempdirs commonly look hidden (`.tmpXXX`).
        .filter_entry(|e| e.depth() == 0 || !is_hidden(e.file_name()))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().extension() != Some(OsStr::new("py")) {
            continue;
        }
        let text = match fs::read_to_string(entry.path()) {
            Ok(t) => t,
            // Skip non-UTF8 / unreadable files quietly — they can't contain
            // a Python pragma comment that we'd recognize anyway.
            Err(_) => continue,
        };
        if !text.contains("no mutate") {
            continue;
        }
        let n = pragma.find_iter(&text).count();
        if n == 0 {
            continue;
        }
        let next = pragma.replace_all(&text, |c: &regex::Captures| {
            let marker = match c.name("form") {
                Some(form) => format!("# fermut: ignore-{}", form.as_str()),
                None => "# fermut: ignore".to_string(),
            };
            let rest: Vec<&str> = [c.name("pre"), c.name("post")]
                .into_iter()
                .flatten()
                .flat_map(|m| m.as_str().split(','))
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect();
            if rest.is_empty() {
                marker
            } else {
                format!("{marker}  # pragma: {}", rest.join(", "))
            }
        });
        if !dry_run {
            fs::write(entry.path(), next.as_bytes())
                .with_context(|| format!("writing {}", entry.path().display()))?;
        }
        touched.push((entry.path().to_path_buf(), n));
    }
    Ok(touched)
}

fn is_hidden(name: &OsStr) -> bool {
    name.to_str()
        .map(|s| s.starts_with('.') && s != ".")
        .unwrap_or(false)
}

/// Render every value of a TOML table as its TOML string form (`"src/"`,
/// `["a", "b"]`, `60`, `true`). The translator handles the per-key shape
/// downstream; the string view keeps the unmapped-key report readable.
fn toml_table_to_strings(table: &toml::value::Table) -> BTreeMap<String, String> {
    table
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string()))
        .collect()
}

/// Tiny line-based INI section extractor. Only handles
/// `key = value` / `key: value` lines; comments via `#` or `;`. Values
/// can span the same line (multi-line continuation common in setup.cfg
/// is folded into one space-joined value).
fn parse_ini_section(text: &str, section: &str) -> Option<BTreeMap<String, String>> {
    let header = format!("[{section}]");
    let mut in_section = false;
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim_end();
        let stripped = line.trim_start();
        if stripped.starts_with('#') || stripped.starts_with(';') || stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') && stripped.ends_with(']') {
            in_section = stripped == header;
            last_key = None;
            continue;
        }
        if !in_section {
            continue;
        }
        // Continuation line: indented and we have a prior key.
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(k) = &last_key {
                if let Some(v) = out.get_mut(k) {
                    v.push(' ');
                    v.push_str(stripped);
                }
                continue;
            }
        }
        // `key = value` or `key : value`.
        let sep = line.find('=').or_else(|| line.find(':'));
        if let Some(i) = sep {
            let key = line[..i].trim().to_string();
            let val = line[i + 1..].trim().to_string();
            last_key = Some(key.clone());
            out.insert(key, val);
        }
    }
    if !in_section && out.is_empty() {
        // We may have entered + left the section without emitting keys
        // (empty `[mutmut]`), but if nothing matched, fall through and
        // return None so the caller can try the next config source.
        return None;
    }
    Some(out)
}

fn first_path(raw: &str) -> Option<PathBuf> {
    // Accept TOML list form, comma-separated form, or a bare quoted path.
    let v = raw.trim();
    if v.starts_with('[') {
        // toml::Value reparse to get the first element.
        if let Ok(value) = toml::from_str::<toml::Value>(&format!("v = {v}")) {
            if let Some(arr) = value.get("v").and_then(|x| x.as_array()) {
                return arr.first().and_then(|x| x.as_str()).map(PathBuf::from);
            }
        }
        return None;
    }
    // Strip surrounding quotes *before* splitting so `"src/, lib/"`
    // tokenizes as `src/` + `lib/`, not `"src/` + `lib/"`.
    let inner = unquote(v);
    let first = inner.split(',').next()?.trim();
    if first.is_empty() {
        return None;
    }
    Some(PathBuf::from(unquote(first)))
}

/// Parse a TOML list of strings (`["-x", "-q"]`) into `Vec<String>`.
/// Returns `None` if the value is not a list of strings — callers surface
/// that as a manual-review entry.
fn parse_string_list(raw: &str) -> Option<Vec<String>> {
    let v = raw.trim();
    if !v.starts_with('[') {
        return None;
    }
    let parsed: toml::Value = toml::from_str(&format!("v = {v}")).ok()?;
    let arr = parsed.get("v")?.as_array()?;
    arr.iter()
        .map(|x| x.as_str().map(String::from))
        .collect::<Option<Vec<_>>>()
}

fn extra_paths_present(raw: &str) -> bool {
    let v = raw.trim();
    if v.starts_with('[') {
        if let Ok(value) = toml::from_str::<toml::Value>(&format!("v = {v}")) {
            if let Some(arr) = value.get("v").and_then(|x| x.as_array()) {
                return arr.len() > 1;
            }
        }
        return false;
    }
    unquote(v)
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .count()
        > 1
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

fn as_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" | "True" | "1" | "yes" | "on" => Some(true),
        "false" | "False" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

#[derive(clap::Args, Debug)]
pub(crate) struct MigrateArgs {
    /// Which tool to migrate from.
    #[arg(value_enum)]
    pub(crate) from: crate::cli::MigrateSourceCli,

    /// Where to start the project-root walk. Defaults to cwd.
    #[arg(default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Explicit source config file. Defaults: `pyproject.toml` /
    /// `setup.cfg` for mutmut, `cosmic-ray.toml` for cosmic-ray.
    #[arg(long, value_name = "PATH")]
    pub(crate) config: Option<std::path::PathBuf>,

    /// Write `[tool.fermut]` into `pyproject.toml` instead of a
    /// standalone `fermut.toml`.
    #[arg(long)]
    pub(crate) pyproject: bool,

    /// Overwrite an existing `fermut.toml` or `[tool.fermut]` block.
    #[arg(long)]
    pub(crate) force: bool,

    /// Print what would be written and which files would be rewritten,
    /// without touching the filesystem.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Skip rewriting `# pragma: no mutate` → `# fermut: ignore`
    /// (mutmut only; no-op for cosmic-ray).
    #[arg(long)]
    pub(crate) no_pragma_rewrite: bool,
}

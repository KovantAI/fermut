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

use anyhow::{Context, Result};
use walkdir::WalkDir;

use super::init;

mod cosmic_ray;
mod mutmut;

use cosmic_ray::translate_cosmic_ray;
use mutmut::translate_mutmut;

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
    source_root: Vec<PathBuf>,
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
    /// Project-relative globs from mutmut `only_mutate`, which `include`
    /// takes as they are.
    include: Vec<String>,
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
        // `join` keeps an absolute root as is.
        let mut scan_roots: Vec<PathBuf> = translation
            .config
            .source_root
            .iter()
            .map(|p| project_root.join(p))
            .collect();
        if scan_roots.is_empty() {
            scan_roots.push(project_root.clone());
        }
        let mut touched = std::collections::BTreeMap::new();
        for root in &scan_roots {
            // By path: a dry run finds a file under nested roots twice.
            touched.extend(rewrite_pragmas(root, opts.dry_run)?);
        }
        if touched.is_empty() {
            println!(
                "\npragma rewrite: no `# pragma: no mutate` markers found under {}.",
                scan_roots
                    .iter()
                    .map(|r| r.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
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
impl FermutConfig {
    fn is_empty(&self) -> bool {
        self.source_root.is_empty()
            && self.tests.is_none()
            && self.runner.is_none()
            && self.pytest_args.is_empty()
            && self.timeout.is_none()
            && self.coverage.is_none()
            && self.isolation.is_none()
            && self.exclude.is_empty()
            && self.include.is_empty()
            && self.ignore_patterns.is_empty()
    }
}

/// Strip the `source_root` prefix from every pending exclude pattern.
/// Patterns that don't sit under `source_root` (or that contain a glob
/// segment in the prefix area) are left verbatim and surfaced as a note,
/// because fermut would otherwise silently fail to match them.
fn normalize_excludes_against_source_root(out: &mut Translation) {
    let prefixes: Vec<String> = out
        .config
        .source_root
        .iter()
        .map(|r| r.to_string_lossy().trim_end_matches('/').to_string())
        .collect();
    if prefixes.is_empty() || prefixes.iter().any(String::is_empty) {
        return;
    }
    let mut warnings: Vec<String> = Vec::new();
    for pat in &mut out.config.exclude {
        let below = |p: &String| pat.strip_prefix(p.as_str())?.strip_prefix('/');
        if let Some(rest) = prefixes.iter().find_map(below) {
            // With several roots `gen/**` would match under each of them, so
            // keep the project-relative form, which `exclude` takes too.
            if prefixes.len() == 1 {
                *pat = rest.to_string();
            }
        } else if prefixes.contains(pat) {
            // Pattern matches source_root itself — meaningless under fermut's
            // collection root (would exclude everything). Surface it.
            warnings.push(format!(
                "exclude pattern `{pat}` equals source_root; review manually."
            ));
        } else if !prefixes.iter().any(|p| pat.starts_with(p.as_str())) {
            warnings.push(format!(
                "exclude pattern `{pat}` does not sit under source_root `{}/`; kept verbatim. Review if it still matches what you intended.",
                prefixes.join("/`, `")
            ));
        }
    }
    out.notes.extend(warnings);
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
    let paths = path_list(raw);
    if paths.len() > 1 {
        out.notes
            .push(format!("`{key}` had multiple entries ({raw}); {on_extra}"));
    }
    paths.into_iter().next()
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
    match c.source_root.as_slice() {
        [] => {}
        [p] => out.push_str(&format!("source_root = \"{}\"\n", p.display())),
        many => {
            let quoted: Vec<String> = many
                .iter()
                .map(|p| format!("\"{}\"", p.display()))
                .collect();
            out.push_str(&format!("source_root = [{}]\n", quoted.join(", ")));
        }
    }
    if let Some(p) = &c.tests {
        out.push_str(&format!("tests = \"{}\"\n", p.display()));
    }
    if let Some(r) = c.runner {
        out.push_str(&format!("runner = \"{r}\"\n"));
    }
    if !c.pytest_args.is_empty() {
        out.push_str(&format!("pytest_args = {}\n", toml_list(&c.pytest_args)));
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
    if !c.include.is_empty() {
        out.push_str(&format!("include = {}\n", toml_list(&c.include)));
    }
    if !c.exclude.is_empty() {
        out.push_str(&format!("exclude = {}\n", toml_list(&c.exclude)));
    }
    if !c.ignore_patterns.is_empty() {
        out.push_str(&format!(
            "ignore_patterns = {}\n",
            toml_list(&c.ignore_patterns)
        ));
    }
    out
}

/// A TOML array of basic strings; regexes carry backslashes.
fn toml_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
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
/// is folded into one newline-joined value).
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
                    v.push('\n');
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

/// The paths in a TOML list, a comma- or newline-separated string (an INI
/// multi-line value) or a bare quoted path.
/// Empty when there are none or the list doesn't parse.
fn path_list(raw: &str) -> Vec<PathBuf> {
    if raw.trim().starts_with('[') {
        let paths = parse_string_list(raw).unwrap_or_default();
        return paths.into_iter().map(PathBuf::from).collect();
    }
    // Strip surrounding quotes *before* splitting so `"src/, lib/"`
    // tokenizes as `src/` + `lib/`, not `"src/` + `lib/"`.
    unquote(raw)
        .split([',', '\n'])
        .map(unquote)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// A list-valued mutmut 3 key: a TOML list, or `setup.cfg`'s one item per line,
/// taken literally as mutmut does. A quoted scalar comes from pyproject.toml,
/// where mutmut wants a list too, and gives `None`.
fn list_value(raw: &str) -> Option<Vec<String>> {
    let v = raw.trim();
    let toml_list = || toml::from_str::<toml::Table>(&format!("v = {v}")).is_ok();
    if v.starts_with(['"', '\'']) || (v.starts_with('[') && toml_list()) {
        return parse_string_list(v);
    }
    Some(
        v.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
    )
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

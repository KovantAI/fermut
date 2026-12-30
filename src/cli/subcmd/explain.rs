//! `fermut explain` — diagnose *why* a survivor likely survived and suggest
//! the next test to write.
//!
//! Reads a prior JSON report (same input as `show`), locates one mutant by id
//! or 1-based index, then layers extra signal on top of the bare detail view:
//!
//! - Surrounding source context with the mutant line marked.
//! - Enclosing `def`/`class` discovered by a backward indent scan.
//! - Operator-specific hint ("tests likely lack equality-boundary case", etc).
//! - Coverage signal — line covered / by which tests — when `--coverage` is
//!   passed.
//! - Closest tests by symbol — grep of the tests tree — when `--tests` is
//!   passed.
//! - A pytest skeleton the user can paste to start the kill.
//! - Optional Anthropic-generated prose + killing test when `--llm` is set.
//!
//! The command first builds an [`ExplainReport`] from heuristics + optional
//! LLM call, then renders it. `--format human` (default) prints the prose
//! laid out for terminals; `--format json` emits the report as machine-
//! readable JSON for agent consumption.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::cli::Format;
use crate::coverage::CoverageContexts;
use crate::llm::cache::{default_cache_path, LlmCache};
use crate::llm::client::client_from_env;
use crate::llm::prompt::{
    build_explain_prompt, cache_key, extract_first_code_block, file_sha256, PromptContext,
    SampleTest,
};
use crate::llm::{LlmCallOpts, DEFAULT_MODEL};
use crate::mutator::operators::{operator_hint, operator_slug};
use crate::mutator::source::{enclosing_symbol, render_source_snippet, EnclosingSymbol};
use crate::mutator::Mutant;
use crate::report::MutantOutcome;
use crate::util::search::{grep_symbol, DEFAULT_GREP_MATCH_LIMIT};

pub struct ExplainOpts {
    pub report: PathBuf,
    pub target: String,
    pub context_lines: usize,
    pub tests: Option<PathBuf>,
    pub coverage: Option<PathBuf>,
    pub llm: bool,
    pub model: Option<String>,
    pub no_cache: bool,
    pub cache_path: Option<PathBuf>,
    pub project_root: PathBuf,
    pub format: Format,
}

/// Built with a caller-resolved `project_root` (via
/// [`crate::cli::current_project_root`]) rather than reading the cwd here, so
/// the conversion is pure and unit-testable.
impl From<(ExplainArgs, PathBuf)> for ExplainOpts {
    fn from((a, project_root): (ExplainArgs, PathBuf)) -> Self {
        let ExplainArgs {
            report,
            target,
            context,
            tests,
            coverage,
            llm,
            model,
            no_cache,
            cache_path,
            format,
        } = a;
        let (report, target) = crate::cli::report_and_target(report, target);
        ExplainOpts {
            report,
            target: target.unwrap_or_default(),
            context_lines: context,
            tests: crate::cli::tests_or_default(tests, &project_root),
            coverage,
            llm,
            model,
            no_cache,
            cache_path,
            project_root,
            format,
        }
    }
}

// ---------------------------------------------------------------------------
// Report shape — stable JSON contract for agent consumers. Add fields with
// care; agents pin on these names.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ExplainReport {
    pub mutant: MutantSummary,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub source_context: SourceContext,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing: Option<EnclosingSummary>,
    pub hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageSignal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_matches: Option<TestMatchesSignal>,
    pub skeleton: TestSkeleton,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm: Option<LlmBlock>,
}

#[derive(Debug, Serialize)]
pub struct MutantSummary {
    pub id: String,
    /// [`Mutant::relative_key`], the id to hand around. Empty (and omitted)
    /// where the caller doesn't print it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub file: String,
    pub line: u32,
    pub operator: String,
    pub original: String,
    pub replacement: String,
}

#[derive(Debug, Serialize)]
pub struct SourceContext {
    pub start_line: u32,
    pub mutant_line: u32,
    pub lines: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct EnclosingSummary {
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CoverageSignal {
    pub covered: bool,
    pub tests: Vec<String>,
    pub note: String,
    /// Set when the coverage file could not be loaded; `covered` is then
    /// meaningless.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TestMatchesSignal {
    pub symbol: String,
    pub matches: Vec<TestMatch>,
}

#[derive(Debug, Serialize)]
pub struct TestMatch {
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Serialize)]
pub struct TestSkeleton {
    pub name: String,
    pub code: String,
}

#[derive(Debug, Serialize)]
pub struct LlmBlock {
    pub model: String,
    pub cached: bool,
    pub response: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_code: Option<String>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn explain(opts: ExplainOpts) -> Result<()> {
    let report_obj = build_explain_report(&opts)?;
    match opts.format {
        Format::Json => render_json(&report_obj)?,
        Format::Human => render_human(&report_obj),
    }
    Ok(())
}

/// Build the structured `ExplainReport` without rendering it. Shared by the
/// `explain` subcommand and the MCP server, so both surfaces compute the
/// same heuristic signal (hint, source context, coverage, skeleton). The
/// optional LLM block is included only when `opts.llm` is set.
pub(crate) fn build_explain_report(opts: &ExplainOpts) -> Result<ExplainReport> {
    let report = crate::report::load(&opts.report)?;

    let outcome = report.find(&opts.target)?;
    let m = outcome.mutant();
    let enclosing = enclosing_symbol(m);

    let coverage = resolve_coverage(opts.coverage.as_deref(), opts.tests.as_deref(), m)?;
    let test_matches = match (&opts.tests, &enclosing) {
        (Some(dir), Some(sym)) => Some(build_test_matches(dir, &sym.name)?),
        _ => None,
    };
    let llm_block = if opts.llm {
        Some(call_llm(
            m,
            opts.context_lines,
            opts.tests.as_deref(),
            enclosing.as_ref(),
            &LlmCallOpts {
                model: opts
                    .model
                    .clone()
                    .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                no_cache: opts.no_cache,
                cache_path: opts
                    .cache_path
                    .clone()
                    .unwrap_or_else(|| default_cache_path(&opts.project_root)),
            },
        )?)
    } else {
        None
    };

    let report_obj = ExplainReport {
        mutant: MutantSummary {
            id: m.id.clone(),
            key: m.relative_key(&crate::util::root::resolve_root(&opts.project_root)),
            file: m.file.display().to_string(),
            line: m.line,
            operator: m.operator.name().to_string(),
            original: m.original.clone(),
            replacement: m.replacement.clone(),
        },
        status: outcome.status_label().to_string(),
        filter: match outcome {
            MutantOutcome::Skipped { filter, .. } => Some(filter.clone()),
            _ => None,
        },
        error: match outcome {
            MutantOutcome::Error { message, .. } => Some(message.clone()),
            _ => None,
        },
        source_context: build_source_context(m, opts.context_lines),
        enclosing: enclosing.as_ref().map(|s| EnclosingSummary {
            kind: s.kind.to_string(),
            name: s.name.clone(),
        }),
        hint: operator_hint(m.operator).to_string(),
        coverage,
        test_matches,
        skeleton: build_skeleton(m, enclosing.as_ref()),
        llm: llm_block,
    };

    Ok(report_obj)
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

fn build_source_context(m: &Mutant, context_lines: usize) -> SourceContext {
    let mut out = SourceContext {
        start_line: m.line,
        mutant_line: m.line,
        lines: Vec::new(),
    };
    let Ok(src) = std::fs::read_to_string(&m.file) else {
        return out;
    };
    let lines: Vec<&str> = src.lines().collect();
    let n = lines.len();
    let line_idx = m.line.saturating_sub(1) as usize;
    if line_idx >= n {
        return out;
    }
    let lo = line_idx.saturating_sub(context_lines);
    let hi = (line_idx + context_lines + 1).min(n);
    out.start_line = (lo as u32) + 1;
    out.lines = lines[lo..hi].iter().map(|s| s.to_string()).collect();
    out
}

/// Coverage signal for `m`. An explicit `--coverage` is always reported (a
/// load failure surfaces as `error`). Without one, discover the project-root
/// `.coverage` like `run` does — and like `run`, drop it silently when it is
/// stale or unusable (e.g. recorded without per-test contexts) rather than
/// claim the line is untested.
fn resolve_coverage(
    explicit: Option<&Path>,
    tests: Option<&Path>,
    m: &Mutant,
) -> Result<Option<CoverageSignal>> {
    if let Some(p) = explicit {
        return build_coverage_signal(p, m).map(Some);
    }
    let tests: Vec<PathBuf> = tests.map(Path::to_path_buf).into_iter().collect();
    let start = m.file.parent().map(Path::to_path_buf);
    let root = match start.as_deref().and_then(crate::util::project_root) {
        Some(r) => r,
        None => std::env::current_dir()?,
    };
    let Some(db) = crate::coverage::discover_coverage_db(&root) else {
        return Ok(None);
    };
    if crate::coverage::stale_coverage_witness(&db, &root, &tests, &root, &root).is_some() {
        return Ok(None);
    }
    let sig = build_coverage_signal(&db, m)?;
    Ok(sig.error.is_none().then_some(sig))
}

fn build_coverage_signal(coverage_path: &Path, m: &Mutant) -> Result<CoverageSignal> {
    let cwd = std::env::current_dir()?;
    let project_root = crate::util::project_root(&cwd).unwrap_or_else(|| cwd.clone());
    let ctx = match CoverageContexts::from_path(coverage_path, &cwd, &project_root) {
        Ok(c) => c,
        Err(e) => {
            return Ok(CoverageSignal {
                covered: false,
                tests: Vec::new(),
                note: format!("could not load coverage: {e}"),
                error: Some(e.to_string()),
            });
        }
    };
    match ctx.tests_for_mutant(m) {
        Some(tests) if !tests.is_empty() => Ok(CoverageSignal {
            covered: true,
            tests: tests.to_vec(),
            note:
                "tests executed this line but did not distinguish the mutation; strengthen their assertions"
                    .to_string(),
            error: None,
        }),
        _ => Ok(CoverageSignal {
            covered: false,
            tests: Vec::new(),
            note: "no test executes this line or the statement around it; add one that exercises it at all"
                .to_string(),
            error: None,
        }),
    }
}

fn build_test_matches(tests_root: &Path, symbol: &str) -> Result<TestMatchesSignal> {
    let raw = grep_symbol(tests_root, symbol, DEFAULT_GREP_MATCH_LIMIT)?;
    let matches = raw
        .into_iter()
        .map(|(path, line)| TestMatch {
            file: path.display().to_string(),
            line,
        })
        .collect();
    Ok(TestMatchesSignal {
        symbol: symbol.to_string(),
        matches,
    })
}

fn build_skeleton(m: &Mutant, enclosing: Option<&EnclosingSymbol>) -> TestSkeleton {
    let target = enclosing.map(|s| s.name.as_str()).unwrap_or("subject");
    let slug = operator_slug(m.operator);
    let name = format!("test_{target}_{slug}");
    let code = format!(
        "def {name}():\n    # mutation: `{orig}` → `{rep}` at {file}:{line}\n    # Assert a behavior that differs under the mutation above.\n    ...\n",
        orig = m.original,
        rep = m.replacement,
        file = m.file.display(),
        line = m.line,
    );
    TestSkeleton { name, code }
}

fn call_llm(
    m: &Mutant,
    context_lines: usize,
    tests_dir: Option<&Path>,
    enclosing: Option<&EnclosingSymbol>,
    opts: &LlmCallOpts,
) -> Result<LlmBlock> {
    let ctx = PromptContext {
        source_snippet: render_source_snippet(m, context_lines),
        enclosing_symbol: enclosing.map(|s| s.name.clone()),
        sample_tests: sample_tests_for_symbol(tests_dir, enclosing.map(|s| s.name.as_str())),
        hint: None,
    };
    let req = build_explain_prompt(m, &ctx, &opts.model);

    let mut cache = if opts.no_cache {
        LlmCache::default()
    } else {
        LlmCache::load(&opts.cache_path)
    };
    let sha = file_sha256(&m.file).unwrap_or_default();
    let key = cache_key(&m.id, &sha, &req.model, &req.user);

    let (response, cached) = match (opts.no_cache, cache.lookup(&key)) {
        (false, Some(hit)) => (hit.to_string(), true),
        _ => {
            let client = client_from_env()?;
            let text = client.complete(&req)?;
            if !opts.no_cache {
                cache.insert(key, text.clone());
                cache.save(&opts.cache_path)?;
            }
            (text, false)
        }
    };

    let extracted_code = extract_first_code_block(&response);
    Ok(LlmBlock {
        model: opts.model.clone(),
        cached,
        response,
        extracted_code,
    })
}

fn sample_tests_for_symbol(tests_dir: Option<&Path>, symbol: Option<&str>) -> Vec<SampleTest> {
    let (Some(dir), Some(sym)) = (tests_dir, symbol) else {
        return Vec::new();
    };
    // Cap small: this caller only needs the first 2 unique-path matches.
    // 8 leaves headroom for hits clustered in the same file.
    let Ok(matches) = grep_symbol(dir, sym, 8) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (path, _) in matches {
        if !seen.insert(path.clone()) {
            continue;
        }
        if out.len() >= 2 {
            break;
        }
        if let Ok(body) = std::fs::read_to_string(&path) {
            let snippet = if body.len() > 4_000 {
                format!(
                    "{}\n# ... (truncated)",
                    &body[..safe_boundary(&body, 4_000)]
                )
            } else {
                body
            };
            out.push(SampleTest {
                path: path.display().to_string(),
                body: snippet,
            });
        }
    }
    out
}

fn safe_boundary(s: &str, mut end: usize) -> usize {
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn render_json(report: &ExplainReport) -> Result<()> {
    let s = serde_json::to_string_pretty(report).context("serializing explain report")?;
    println!("{s}");
    Ok(())
}

fn render_human(r: &ExplainReport) {
    print_header(r);
    print_source(r);
    print_hint(r);
    print_coverage(r);
    print_test_matches(r);
    print_skeleton(r);
    print_llm(r);
}

/// Mutant identity block: location, operator, status, id, the mutation itself,
/// plus the filter/error lines when present.
fn print_header(r: &ExplainReport) {
    println!("{}:{}", r.mutant.file, r.mutant.line);
    println!("operator : {}", r.mutant.operator);
    println!("status   : {}", r.status);
    println!("id       : {}", r.mutant.id);
    if !r.mutant.key.is_empty() {
        println!("key      : {}", r.mutant.key);
    }
    println!(
        "mutation : `{}` → `{}`",
        r.mutant.original, r.mutant.replacement
    );
    if let Some(f) = &r.filter {
        println!("filter   : {f}");
    }
    if let Some(e) = &r.error {
        println!("error    : {e}");
    }
    println!();
}

/// Surrounding source context with the mutant line marked (`►`), or a notice
/// when the file was unreadable.
fn print_source(r: &ExplainReport) {
    if r.source_context.lines.is_empty() {
        println!("(source unreadable: {})", r.mutant.file);
        return;
    }
    let max_line = r.source_context.start_line as usize + r.source_context.lines.len();
    let width = max_line.to_string().len().max(3);
    println!("source:");
    for (i, line) in r.source_context.lines.iter().enumerate() {
        let absolute = r.source_context.start_line as usize + i;
        let marker = if absolute as u32 == r.source_context.mutant_line {
            "►"
        } else {
            " "
        };
        println!("  {marker} {:>width$}  {}", absolute, line, width = width);
    }
    println!();
}

/// Enclosing `def`/`class` (when found) and the operator-specific hint line.
fn print_hint(r: &ExplainReport) {
    if let Some(s) = &r.enclosing {
        println!("enclosing: {} {}", s.kind, s.name);
    }
    println!("hint     : {}", r.hint);
}

/// Coverage signal — which tests executed the line, or that none did.
fn print_coverage(r: &ExplainReport) {
    let Some(c) = &r.coverage else { return };
    if let Some(e) = &c.error {
        println!("\ncoverage : could not load coverage: {e}");
    } else if c.covered {
        println!("\ncoverage : {} test(s) executed this line:", c.tests.len());
        for t in c.tests.iter().take(10) {
            println!("  - {t}");
        }
        if c.tests.len() > 10 {
            println!("  ... ({} more)", c.tests.len() - 10);
        }
        println!("→ {}", c.note);
    } else {
        println!(
            "\ncoverage : NO test executes {}:{}",
            r.mutant.file, r.mutant.line
        );
        println!("→ {}", c.note);
    }
}

/// Tests that reference the mutant's symbol by name (grep of the tests tree).
fn print_test_matches(r: &ExplainReport) {
    let Some(t) = &r.test_matches else { return };
    if t.matches.is_empty() {
        println!(
            "\ntests   : no test file mentions `{}`. Likely no direct test exists.",
            t.symbol
        );
    } else {
        println!("\ntests   : `{}` referenced in:", t.symbol);
        for m in t.matches.iter().take(8) {
            println!("  - {}:{}", m.file, m.line);
        }
        if t.matches.len() > 8 {
            println!("  ... ({} more)", t.matches.len() - 8);
        }
    }
}

/// The pytest skeleton the user can paste to start the kill.
fn print_skeleton(r: &ExplainReport) {
    println!("\nsuggested test skeleton:");
    println!("```python");
    print!("{}", r.skeleton.code);
    println!("```");
    let sel = if r.mutant.key.is_empty() {
        &r.mutant.id
    } else {
        &r.mutant.key
    };
    println!("then check it kills: fermut run --mutant '{sel}'");
}

/// Optional Anthropic-generated prose + killing test.
fn print_llm(r: &ExplainReport) {
    if let Some(l) = &r.llm {
        let tag = if l.cached { " (cached)" } else { "" };
        println!("\nllm ({}){tag}:\n{}", l.model, l.response);
    }
}

#[cfg(test)]
mod tests;

#[derive(clap::Args, Debug)]
pub(crate) struct ExplainArgs {
    /// JSON report from `fermut run` (e.g. `.fermut/last.json`, which every
    /// `run` writes).
    #[arg(required = true)]
    pub(crate) report: Option<std::path::PathBuf>,

    /// Mutant selector: 1-based index into the report, or substring of
    /// mutant id (matches `fermut show`'s selector grammar).
    pub(crate) target: Option<String>,

    /// Number of source lines to show on each side of the mutant line.
    #[arg(long, default_value_t = 5)]
    pub(crate) context: usize,

    /// Tests directory to grep for the enclosing symbol. Defaults to
    /// `tests/` when it exists under the current directory.
    #[arg(long, num_args = 0..=1, default_missing_value = "tests")]
    pub(crate) tests: Option<std::path::PathBuf>,

    /// Coverage data with per-test contexts: coverage.py's `.coverage`
    /// SQLite DB or a `coverage json --show-contexts` export (format is
    /// sniffed). Without the flag, a `.coverage` DB at the project root is
    /// auto-discovered. When present, the explanation includes whether any
    /// test executed the mutant line and which tests they were.
    #[arg(long, num_args = 0..=1, default_missing_value = "coverage.json")]
    pub(crate) coverage: Option<std::path::PathBuf>,

    /// Augment the heuristic explanation with an Anthropic-generated
    /// prose explanation + killing test. Requires `ANTHROPIC_API_KEY`
    /// (or `FERMUT_LLM_MOCK=1` for offline runs).
    #[arg(long)]
    pub(crate) llm: bool,

    /// Anthropic model id. Defaults to `claude-sonnet-5-6`.
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Disable the LLM response cache.
    #[arg(long)]
    pub(crate) no_cache: bool,

    /// Custom path for the LLM response cache. Defaults to
    /// `.fermut/llm-cache.json` under the project root.
    #[arg(long)]
    pub(crate) cache_path: Option<std::path::PathBuf>,

    /// Output format. `human` (default) prints the laid-out terminal
    /// view. `json` emits the structured `ExplainReport` for agent
    /// consumers.
    #[arg(long, value_enum, default_value_t = crate::cli::Format::Human)]
    pub(crate) format: crate::cli::Format,
}

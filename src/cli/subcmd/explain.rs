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
use crate::filter::coverage::CoverageContexts;
use crate::llm::cache::{default_cache_path, LlmCache};
use crate::llm::client::client_from_env;
use crate::llm::prompt::{
    build_explain_prompt, cache_key, extract_first_code_block, file_sha256, PromptContext,
    SampleTest,
};
use crate::llm::{LlmCallOpts, DEFAULT_MODEL};
use crate::mutator::{Mutant, Operator};
use crate::report::{MutantOutcome, Report};
use crate::util::search::{extract_ident, grep_symbol, indent_of, DEFAULT_GREP_MATCH_LIMIT};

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
/// `--tests` when given, else `<project_root>/tests` when that directory
/// exists. clap's `default_missing_value` only covers a bare `--tests`; an
/// omitted flag would otherwise mean no style samples and no apply target.
pub(crate) fn tests_or_default(tests: Option<PathBuf>, project_root: &Path) -> Option<PathBuf> {
    tests.or_else(|| {
        let dir = project_root.join("tests");
        dir.is_dir().then_some(dir)
    })
}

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
            tests: tests_or_default(tests, &project_root),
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

    let outcome = locate_outcome(&report, &opts.target)?;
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
            key: m.relative_key(&crate::history::resolve_root(&opts.project_root)),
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
    let start = m.file.parent().map(Path::to_path_buf);
    let root = match start.as_deref().and_then(crate::runner::find_project_root) {
        Some(r) => r,
        None => std::env::current_dir()?,
    };
    let Some(db) = crate::cli::build_config::discover_coverage_db(&root) else {
        return Ok(None);
    };
    if crate::cli::build_config::stale_coverage_witness(&db, &root, tests, &root, &root).is_some() {
        return Ok(None);
    }
    let sig = build_coverage_signal(&db, m)?;
    Ok(sig.error.is_none().then_some(sig))
}

fn build_coverage_signal(coverage_path: &Path, m: &Mutant) -> Result<CoverageSignal> {
    let cwd = std::env::current_dir()?;
    let project_root = crate::runner::find_project_root(&cwd).unwrap_or_else(|| cwd.clone());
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
    let key = cache_key(&m.id, &sha, &req.user);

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

/// Render `±context_lines` around the mutated line, with a `►` marker on
/// the mutation row. Shared with `suggest` so both subcommands present the
/// same view of the source. Empty string on read error or out-of-range
/// `m.line` — callers are expected to tolerate a missing snippet.
pub(crate) fn render_source_snippet(m: &Mutant, context_lines: usize) -> String {
    let Ok(src) = std::fs::read_to_string(&m.file) else {
        return String::new();
    };
    let lines: Vec<&str> = src.lines().collect();
    let n = lines.len();
    let line_idx = m.line.saturating_sub(1) as usize;
    if line_idx >= n {
        return String::new();
    }
    let lo = line_idx.saturating_sub(context_lines);
    let hi = (line_idx + context_lines + 1).min(n);
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate().take(hi).skip(lo) {
        let marker = if i == line_idx { '►' } else { ' ' };
        out.push(marker);
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out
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

// ---------------------------------------------------------------------------
// Explain-specific helpers (enclosing-symbol scan, operator hint/slug table).
// Generic text scanning lives in `crate::util::search`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct EnclosingSymbol {
    pub kind: &'static str,
    pub name: String,
}

/// Walk backwards from the mutant line, find the nearest `def`/`class` whose
/// indentation is strictly less than the mutant line's indentation. Good
/// enough for clean Python; deliberately not a real parser.
pub(crate) fn enclosing_symbol(m: &Mutant) -> Option<EnclosingSymbol> {
    let src = std::fs::read_to_string(&m.file).ok()?;
    let lines: Vec<&str> = src.lines().collect();
    let idx = (m.line as usize).checked_sub(1)?;
    if idx >= lines.len() {
        return None;
    }
    let target_indent = indent_of(lines[idx]);
    for back in (0..=idx).rev() {
        let line = lines[back];
        let ind = indent_of(line);
        if back != idx && ind >= target_indent {
            continue;
        }
        let stripped = &line[ind..];
        if let Some(rest) = stripped.strip_prefix("def ") {
            if let Some(name) = extract_ident(rest) {
                return Some(EnclosingSymbol { kind: "def", name });
            }
        } else if let Some(rest) = stripped.strip_prefix("async def ") {
            if let Some(name) = extract_ident(rest) {
                return Some(EnclosingSymbol { kind: "def", name });
            }
        } else if let Some(rest) = stripped.strip_prefix("class ") {
            if let Some(name) = extract_ident(rest) {
                return Some(EnclosingSymbol {
                    kind: "class",
                    name,
                });
            }
        }
    }
    None
}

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
    }
}

fn locate_outcome<'a>(report: &'a Report, target: &str) -> Result<&'a MutantOutcome> {
    locate_outcome_impl(&report.outcomes, target)
}

/// Resolve a selector to exactly one outcome: a 1-based index, the full
/// `mutant.id` or key (absolute or relative, see [`Mutant::relative_key`]), or
/// any substring of either key or id, or of the printed `describe()` row (so the
/// `file:line@offset …` form shown in `run`/`show` works). A partial selector
/// like `file:line@offset` can match several mutants when one offset hosts
/// multiple operators — return an error listing the candidates rather than
/// silently picking the first (which may be a *killed* mutant, poisoning an
/// agent loop). An exact `id` match always wins and is never ambiguous.
pub(crate) fn locate_outcome_impl<'a>(
    outcomes: &'a [MutantOutcome],
    target: &str,
) -> Result<&'a MutantOutcome> {
    anyhow::ensure!(!target.is_empty(), "missing mutant selector (index or id)");
    if let Ok(idx) = target.parse::<usize>() {
        if idx >= 1 {
            return outcomes
                .get(idx - 1)
                .ok_or_else(|| anyhow::anyhow!("no outcome at index {idx}"));
        }
    }
    // Exact id or key wins outright — unique by construction, never ambiguous.
    if let Some(o) = outcomes
        .iter()
        .find(|o| o.mutant().id == target || o.mutant().key == target)
    {
        return Ok(o);
    }
    // A relative key or id: the absolute one ends with a separator + it.
    let ends = |s: &str| {
        s.strip_suffix(target)
            .is_some_and(|head| head.ends_with(['/', '\\']))
    };
    let suffixed: Vec<&MutantOutcome> = outcomes
        .iter()
        .filter(|o| ends(&o.mutant().id) || ends(&o.mutant().key))
        .collect();
    if let [one] = suffixed.as_slice() {
        return Ok(one);
    }
    let matches: Vec<&MutantOutcome> = outcomes
        .iter()
        .filter(|o| {
            let m = o.mutant();
            m.id.contains(target) || m.key.contains(target) || m.describe().contains(target)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(anyhow::anyhow!("no mutant matches `{target}`")),
        [one] => Ok(one),
        many => {
            let list = many
                .iter()
                .map(|o| format!("  {}  [{}]", o.mutant().id, o.status_label()))
                .collect::<Vec<_>>()
                .join("\n");
            Err(anyhow::anyhow!(
                "selector `{target}` is ambiguous — {} mutants match (e.g. multiple operators \
                 at one offset):\n{list}\nPass the full mutant id or the outcome index.",
                many.len()
            ))
        }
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

    /// Anthropic model id. Defaults to `claude-sonnet-4-6`.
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

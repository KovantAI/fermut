//! fermut — Rust-powered, ty-aware mutation testing for Python.
//!
//! Top-level crate module map:
//!
//! | Module | Responsibility |
//! |--------|----------------|
//! | `cli` | clap parser, config building, `--watch` loop, subcommand dispatch (`run`, `list`, `show`, `clean`, `completions`, `migrate`, `explain`, `init`, `coverage`, `suggest`, `dashboard`, `trend`, `doctor`, `mcp`, `autofix`, `score`, `next`, `baseline`, `pr_comment`, …) |
//! | `config` | Runtime `Config`, TOML schema, walk-up loader |
//! | `mutator` | Python AST visitor + operator catalog → `Mutant` candidates |
//! | `emit` | Splice a `Mutant`'s replacement into the source byte range |
//! | `equiv` | Equivalent-mutant detector: AST patterns + CPython bytecode identity |
//! | `filter` | `Filter` trait + composable filter chain (ty, coverage, operators, diff, shard, …) |
//! | `runner` | `Runner` trait + pytest / unittest implementations |
//! | `engine` | Top-level orchestration: parse → filter → run → report (parallel) |
//! | `coverage` | Per-test coverage: read `.coverage`, which tests ran each line, freshness |
//! | `cov_identity` | Source identity for the `coverage` cache mode: global layer + per-test def digests |
//! | `test_tree` | Content fingerprints of the test-suite tree, folded into cache keys |
//! | `cache` | Per-mutant result cache keyed on `(mutant.id, ast_hash(file), scope)` |
//! | `ast_hash` | Structural AST hash of a Python source file (whitespace/comment-insensitive) |
//! | `outcome` | One mutant's verdict (`MutantOutcome`), and the counts and scores over them |
//! | `report` | `Report` + writers (json/junit/html/markdown) + GHA annotations |
//! | `history` | Per-run history log (`.fermut/history.jsonl`) powering `trend`/`score` |
//! | `flaky` | Tests seen to flake; their kills are re-checked before they stand |
//! | `kill_order` | Smart test ordering — historical "which test killed this mutant kind" first |
//! | `ledger` | Mutant ledger (`.fermut/ledger.toml`): mark mutants equivalent/accepted by key |
//! | `subsume` | Dominator mutants from recorded kill-sets (`fermut subsume`) + dominator score |
//! | `llm` | LLM integration: Anthropic Messages API client + prompt builders + cache |
//! | `sync` | Internal sync helpers (e.g. `lock_recover` for poisoned `Mutex`es) |
//! | `util` | Small shared helpers (path display/relativizing, ETXTBSY spawn retry, search) |

pub(crate) mod ast_hash;
pub(crate) mod cache;
pub(crate) mod cli;
pub(crate) mod config;
pub(crate) mod cov_identity;
pub(crate) mod coverage;
pub(crate) mod emit;
pub(crate) mod engine;
pub(crate) mod equiv;
pub(crate) mod filter;
pub(crate) mod flaky;
pub(crate) mod history;
pub(crate) mod kill_order;
pub(crate) mod ledger;
pub(crate) mod llm;
pub(crate) mod mutator;
pub(crate) mod outcome;
pub(crate) mod report;
pub(crate) mod runner;
pub(crate) mod subsume;
pub(crate) mod sync;
pub(crate) mod test_tree;
pub(crate) mod util;

/// Where to report a broken internal assumption. Error messages that mean
/// "fermut guessed wrong about this project" end with it, and so does the
/// panic hook in `main.rs`.
#[doc(hidden)]
pub const ISSUES_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/issues");

/// The docs table of error messages and their fixes. The errors a new user
/// is most likely to hit end with it.
#[doc(hidden)]
pub const TROUBLESHOOTING_URL: &str =
    "https://fermut.readthedocs.io/en/latest/reference/troubleshooting/#by-error-message";

/// The CLI entry point — the crate's only supported public API (`main.rs`).
pub use cli::Cli;

// Bench-only hooks for `examples/bench_isolation.rs`; not a supported API.
#[doc(hidden)]
pub use config::IsolationMode;
#[doc(hidden)]
pub use runner::time_mirror_build;

// Fuzz-only hooks for `fuzz/fuzz_targets/`; not a supported API.
#[doc(hidden)]
pub use emit::patch_source;
#[doc(hidden)]
pub use mutator::visitor::collect as collect_mutants;

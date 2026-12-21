//! cosmic-ray → fermut: config key mapping, exclude normalization.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use super::{apply_runner_command, normalize_excludes_against_source_root, Translation};

pub(super) fn translate_cosmic_ray(
    project_root: &Path,
    explicit: Option<&Path>,
) -> Result<Translation> {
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

pub(super) fn translate_cosmic_ray_key(key: &str, value: &toml::Value, out: &mut Translation) {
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

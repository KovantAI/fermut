//! Build info for `fermut --version`: git SHA + dirty flag, and the ruff tag
//! the parser (and embedded ty) are pinned to. Outside a git checkout (sdist,
//! crates.io) the SHA is `unknown`.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `tag = "..."` on the `ruff_python_parser` line of Cargo.toml.
fn ruff_tag(manifest: &str) -> Option<String> {
    let line = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("ruff_python_parser"))?;
    let rest = &line[line.find("tag = \"")? + 7..];
    Some(rest[..rest.find('"')?].to_string())
}

fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Re-check the dirty flag when tracked sources change.
    println!("cargo:rerun-if-changed=src");
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        // HEAD moves on checkout, index on commit/stage; refs on commit.
        for f in ["HEAD", "index", "refs"] {
            println!("cargo:rerun-if-changed={dir}/{f}");
        }
    }

    let sha = match git(&["rev-parse", "--short=10", "HEAD"]) {
        Some(sha) => {
            // Only tracked files count: build output and scratch files
            // shouldn't mark a release build dirty.
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| !s.is_empty());
            if dirty {
                format!("{sha}-dirty")
            } else {
                sha
            }
        }
        None => "unknown".to_string(),
    };
    let manifest = std::fs::read_to_string("Cargo.toml").unwrap_or_default();
    let ruff = ruff_tag(&manifest).unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=FERMUT_GIT_SHA={sha}");
    println!("cargo:rustc-env=FERMUT_RUFF_TAG={ruff}");
}

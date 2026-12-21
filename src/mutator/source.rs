//! Source-text views of a mutant for humans and agents: the `►`-marked
//! snippet and the nearest enclosing `def`/`class`. Read the mutant's file
//! directly; generic text scanning lives in `crate::util::search`.

use crate::mutator::Mutant;
use crate::util::search::{extract_ident, indent_of};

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

#[cfg(test)]
mod tests;

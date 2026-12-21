//! Identify exposed omission markers in the assembled file. Delimiters that
//! double as operators or globs must only hide text in the right context.
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    HashComments,
    JavaScript,
    Rust,
    Markdown,
    Common,
}

impl Syntax {
    pub(super) fn for_path(path: &str) -> Self {
        let name = path.rsplit('/').next().unwrap().to_ascii_lowercase();
        if matches!(name.as_str(), "makefile" | "gnumakefile") || name.starts_with("makefile.") {
            return Self::HashComments;
        }
        match name.rsplit_once('.').map(|(_, ext)| ext) {
            Some("py" | "pyi" | "pyw" | "mk" | "mak") => Self::HashComments,
            Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts") => Self::JavaScript,
            Some("rs") => Self::Rust,
            Some("md" | "markdown") => Self::Markdown,
            _ => Self::Common,
        }
    }

    // Keep byte offsets so the caller can check provenance across edits.
    pub(super) fn marker_ranges(self, text: &str) -> impl Iterator<Item = Range<usize>> {
        let mut rest = text;
        let mut interpolations = Vec::new();
        let mut scan_fences = self == Self::Markdown;
        let slash_comments = matches!(self, Self::Rust | Self::JavaScript | Self::Common);
        std::iter::from_fn(move || {
            while let Some(ch) = rest.chars().next() {
                let start = text.len() - rest.len();
                let token = rest;
                rest = &rest[ch.len_utf8()..];
                if scan_fences && (start == 0 || text[..start].ends_with('\n')) {
                    if let Some((delimiter, width, body)) = opening_fence(token) {
                        if let Some(tail) = after_fence(delimiter, width, body) {
                            rest = tail;
                            continue;
                        }
                        // An unclosed example cannot hide markers. Avoid rescanning
                        // the rest of the file for each apparent opener inside it.
                        scan_fences = false;
                    }
                }
                match ch {
                    '[' => {
                        if let Some(marker) = crate::context::OMISSION_MARKERS
                            .iter()
                            .copied()
                            .chain([super::PREVIEW_GAP])
                            .find(|marker| token.starts_with(marker))
                        {
                            return Some(start..start + marker.len());
                        }
                    }
                    'r' if self == Self::Rust => rest = after_raw_string(rest).unwrap_or(rest),
                    '\\' if rest.starts_with(['\\', '"', '\'', '`']) => rest = &rest[1..],
                    '`' if self == Self::JavaScript => {
                        rest = template_text(rest, &mut interpolations)
                    }
                    '{' => {
                        if let Some(depth) = interpolations.last_mut() {
                            *depth += 1;
                        }
                    }
                    '}' => {
                        if let Some(depth) = interpolations.last_mut() {
                            if *depth == 0 {
                                interpolations.pop();
                                rest = template_text(rest, &mut interpolations);
                            } else {
                                *depth -= 1;
                            }
                        }
                    }
                    '"' | '\'' | '`' => {
                        rest = after_quote(rest, ch, self == Self::Rust && ch == '"')
                    }
                    '/' if slash_comments && rest.starts_with('*') => {
                        rest = rest[1..].split_once("*/").map_or("", |(_, tail)| tail);
                    }
                    '<' if matches!(self, Self::Markdown | Self::Common)
                        && rest.starts_with("!--") =>
                    {
                        rest = rest[3..].split_once("-->").map_or("", |(_, tail)| tail);
                    }
                    '/' if slash_comments && rest.starts_with('/') => rest = after_line(rest),
                    '-' if self == Self::Common && rest.starts_with("- ") => {
                        rest = after_line(rest)
                    }
                    '#' if self == Self::HashComments
                        || (self == Self::Common
                            && (start == 0 || text[..start].ends_with(char::is_whitespace))) =>
                    {
                        rest = after_line(rest);
                    }
                    _ => {}
                }
            }
            None
        })
    }
}

fn after_line(text: &str) -> &str {
    text.split_once(['\r', '\n']).map_or("", |(_, tail)| tail)
}

fn after_quote(text: &str, quote: char, multiline: bool) -> &str {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            c if c == quote => return chars.as_str(),
            '\r' | '\n' if !multiline => break,
            '\\' => {
                chars.next();
            }
            _ => {}
        }
    }
    text
}

fn after_raw_string(after_r: &str) -> Option<&str> {
    let body = after_r.trim_start_matches('#');
    let hashes = &after_r[..after_r.len() - body.len()];
    let body = body.strip_prefix('"')?;
    body.split_once(&format!("\"{hashes}"))
        .map(|(_, tail)| tail)
}

// Each ${...} resumes scanning code. Count inner braces separately for each
// nested template without recursing on untrusted input.
fn template_text<'a>(text: &'a str, interpolations: &mut Vec<usize>) -> &'a str {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '`' => return chars.as_str(),
            '$' if chars.as_str().starts_with('{') => {
                interpolations.push(0);
                return &chars.as_str()[1..];
            }
            '\\' => {
                chars.next();
            }
            _ => {}
        }
    }
    text
}

fn opening_fence(text: &str) -> Option<(char, usize, &str)> {
    let opening = text.trim_start_matches(' ');
    let delimiter = opening.chars().next()?;
    if text.len() - opening.len() > 3 || !matches!(delimiter, '`' | '~') {
        return None;
    }
    let info = opening.trim_start_matches(delimiter);
    let width = opening.len() - info.len();
    let (info, body) = info.split_once('\n')?;
    if width < 3 || (delimiter == '`' && info.contains('`')) {
        return None;
    }
    Some((delimiter, width, body))
}

fn after_fence(delimiter: char, width: usize, mut body: &str) -> Option<&str> {
    while !body.is_empty() {
        let (line, tail) = body.split_once('\n').unwrap_or((body, ""));
        let close = line.trim_start_matches(' ');
        let suffix = close.trim_start_matches(delimiter);
        if line.len() - close.len() <= 3
            && close.len() - suffix.len() >= width
            && suffix.trim().is_empty()
        {
            return Some(tail);
        }
        body = tail;
    }
    None
}

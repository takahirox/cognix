//! Identify exposed omission markers in the assembled file. Delimiters that
//! double as operators or globs must only hide text in the right context.
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    HashComments,
    Globs,
    Python,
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
            Some("mk" | "mak") => Self::HashComments,
            Some(
                "sh" | "bash" | "zsh" | "ksh" | "fish" | "gitignore" | "dockerignore" | "npmignore"
                | "ignore",
            ) => Self::Globs,
            Some("py" | "pyi" | "pyw") => Self::Python,
            Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts") => Self::JavaScript,
            Some("rs") => Self::Rust,
            Some("md" | "markdown") => Self::Markdown,
            _ => Self::Common,
        }
    }

    // Keep byte offsets so the caller can check provenance across edits.
    pub(super) fn marker_ranges(self, text: &str) -> impl Iterator<Item = Range<usize>> {
        let mut rest = text;
        let mut interpolations = Vec::<(Literal, usize)>::new();
        let mut js = JsContext::default();
        let mut scan_fences = self == Self::Markdown;
        let mut scan_blocks = true;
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
                // Comments and whitespace leave the preceding JS token in effect.
                if slash_comments && ch == '/' {
                    if scan_blocks && rest.starts_with('*') {
                        match after_block_comment(&rest[1..], self == Self::Rust) {
                            Some(tail) => rest = tail,
                            // An unmatched /* in an unknown format may be a glob.
                            // No later opener can have a matching end either.
                            None if self == Self::Common => scan_blocks = false,
                            None => rest = "",
                        }
                        continue;
                    }
                    if rest.starts_with('/') {
                        rest = after_line(rest);
                        continue;
                    }
                }
                if self == Self::JavaScript && !ch.is_whitespace() {
                    if let Some(tail) = js.consume(ch, token) {
                        rest = tail;
                        continue;
                    }
                }
                if let Some((_, depth)) = interpolations.last_mut() {
                    match ch {
                        '{' => *depth += 1,
                        '}' if *depth == 1 => {
                            let (literal, _) = interpolations.pop().unwrap();
                            rest = literal.scan(rest, &mut interpolations);
                        }
                        '}' => *depth -= 1,
                        '(' | '[' if self == Self::Python => *depth += 1,
                        ')' | ']' if self == Self::Python && *depth > 1 => *depth -= 1,
                        // Only a top-level colon starts a format specifier.
                        // Its '#' is a flag. Keep scanning nested fields and markers.
                        ':' if self == Self::Python && *depth == 1 => {
                            rest = rest.trim_start_matches(|c| {
                                !matches!(c, '{' | '}' | '[' | '\r' | '\n')
                            });
                        }
                        _ => {}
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
                    // A label or lifetime has no closing quote. Only a single
                    // character or an escape can start a Rust character literal.
                    '\'' if self == Self::Rust && !rest.starts_with('\\') => {
                        let mut chars = rest.chars();
                        chars.next();
                        if let Some(tail) = chars.as_str().strip_prefix('\'') {
                            rest = tail;
                        }
                    }
                    '\\' if rest.starts_with(['\\', '"', '\'', '`']) => rest = &rest[1..],
                    '"' | '\'' | '`' => {
                        let literal = Literal::open(self, &text[..start], token);
                        let body = &token[literal.delimiter.len()..];
                        rest = literal.scan(body, &mut interpolations);
                    }
                    '<' if matches!(self, Self::Markdown | Self::Common)
                        && rest.starts_with("!--") =>
                    {
                        rest = rest[3..].split_once("-->").map_or("", |(_, tail)| tail);
                    }
                    '-' if self == Self::Common && rest.starts_with("- ") => {
                        rest = after_line(rest)
                    }
                    '#' if matches!(self, Self::HashComments | Self::Python)
                        || (matches!(self, Self::Common | Self::Globs)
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

// A slash can begin a pattern where an operand or statement is expected.
// Remember control-flow parentheses so `if (ok) /.../` differs from `f() / n`.
#[derive(Default)]
struct JsContext {
    position: JsPosition,
    control_parens: Vec<bool>,
}

#[derive(Default)]
enum JsPosition {
    #[default]
    ExpectOperand,
    AfterValue,
    AfterDot,
    AfterControl,
}

impl JsContext {
    // Consume JS-specific tokens and leave quotes, braces and markers to
    // the shared scanner.
    fn consume<'a>(&mut self, ch: char, token: &'a str) -> Option<&'a str> {
        use JsPosition::*;
        let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
        // Consume a JSX closing tag (including </>) before its slash
        // can start a regex spanning the next expression.
        if let Some(tag) = token.strip_prefix("</") {
            let end = tag.trim_start_matches(|c| word(c) || matches!(c, '-' | '.' | ':'));
            if let Some(tail) = end.trim_start().strip_prefix('>') {
                self.position = AfterValue;
                return Some(tail);
            }
        }
        if word(ch) {
            let tail = token.trim_start_matches(word);
            self.position = match &token[..token.len() - tail.len()] {
                _ if matches!(self.position, AfterDot) => AfterValue,
                "if" | "while" | "for" | "with" => AfterControl,
                "return" | "throw" | "case" | "typeof" | "void" | "delete" | "yield" | "await"
                | "in" | "instanceof" | "default" | "else" | "do" => ExpectOperand,
                _ => AfterValue,
            };
            return Some(tail);
        }
        self.position = match ch {
            '/' if matches!(self.position, ExpectOperand) => {
                if let Some(tail) = after_regex(&token[1..]) {
                    self.position = AfterValue;
                    return Some(tail);
                }
                ExpectOperand
            }
            // Prefix and postfix operators preserve the operand position.
            '+' | '-' if token[1..].starts_with(ch) => return Some(&token[2..]),
            '!' => return Some(&token[1..]),
            '(' => {
                self.control_parens
                    .push(matches!(self.position, AfterControl));
                ExpectOperand
            }
            ')' if self.control_parens.pop().unwrap_or(false) => ExpectOperand,
            '.' => AfterDot,
            _ if "[{=,:;?&|+-*/%^~<>".contains(ch) => ExpectOperand,
            _ => AfterValue,
        };
        None
    }
}

// A slash inside a character class or following a backslash belongs to
// the pattern, even when its neighbor would normally start a comment.
fn after_regex(text: &str) -> Option<&str> {
    let mut chars = text.chars();
    let mut in_class = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => break,
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => return Some(chars.as_str()),
            _ => {}
        }
    }
    None
}

fn after_line(text: &str) -> &str {
    text.split_once(['\r', '\n']).map_or("", |(_, tail)| tail)
}

fn after_block_comment(body: &str, nested: bool) -> Option<&str> {
    if !nested {
        return body.split_once("*/").map(|(_, tail)| tail);
    }
    let mut depth = 1;
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '/' if chars.as_str().starts_with('*') => {
                chars.next();
                depth += 1;
            }
            '*' if chars.as_str().starts_with('/') => {
                chars.next();
                depth -= 1;
                if depth == 0 {
                    return Some(chars.as_str());
                }
            }
            _ => {}
        }
    }
    None
}

fn after_raw_string(after_r: &str) -> Option<&str> {
    let body = after_r.trim_start_matches('#');
    let hashes = &after_r[..after_r.len() - body.len()];
    let body = body.strip_prefix('"')?;
    body.split_once(&format!("\"{hashes}"))
        .map(|(_, tail)| tail)
}

struct Literal<'a> {
    delimiter: &'a str,
    multiline: bool,
    template: bool,
    formatted: bool,
}

impl<'a> Literal<'a> {
    fn open(syntax: Syntax, before: &str, token: &'a str) -> Self {
        let python = syntax == Syntax::Python && !token.starts_with('`');
        let triple = python && (token.starts_with("\"\"\"") || token.starts_with("'''"));
        let template = syntax == Syntax::JavaScript && token.starts_with('`');
        let formatted = python && {
            let prefix = before
                .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
                .next()
                .unwrap();
            ["f", "fr", "rf"]
                .iter()
                .any(|p| prefix.eq_ignore_ascii_case(p))
        };
        Self {
            delimiter: &token[..if triple { 3 } else { 1 }],
            multiline: triple || template || (syntax == Syntax::Rust && token.starts_with('"')),
            template,
            formatted,
        }
    }

    // Return the opening brace to the code scanner. Each nested expression
    // keeps its own nesting depth and literal to resume without recursion.
    fn scan(self, text: &'a str, stack: &mut Vec<(Self, usize)>) -> &'a str {
        let mut chars = text.char_indices();
        while let Some((offset, ch)) = chars.next() {
            let token = &text[offset..];
            if let Some(tail) = token.strip_prefix(self.delimiter) {
                return tail;
            }
            match ch {
                '\r' | '\n' if !self.multiline => break,
                '$' if self.template && chars.as_str().starts_with('{') => {
                    stack.push((self, 0));
                    return chars.as_str();
                }
                '{' if self.formatted => {
                    if chars.as_str().starts_with('{') {
                        chars.next();
                    } else {
                        stack.push((self, 0));
                        return token;
                    }
                }
                '\\' => {
                    // A backslash does not escape an f-string replacement field.
                    if !(self.formatted && chars.as_str().starts_with('{')) {
                        chars.next();
                    }
                }
                _ => {}
            }
        }
        text
    }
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

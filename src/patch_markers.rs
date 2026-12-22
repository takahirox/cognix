//! Identify exposed omission markers in the assembled file. Delimiters that
//! double as operators or globs must only hide text in the right context.
use std::{collections::VecDeque, ops::Range};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    HashComments,
    Globs,
    Yaml,
    Shell,
    Css,
    Python,
    Toml,
    JavaScript { jsx: bool },
    Cxx,
    Go,
    Rust,
    Markdown,
    Common,
}

impl Syntax {
    pub(super) fn for_source(path: &str, text: &str) -> Self {
        let name = path.rsplit('/').next().unwrap().to_ascii_lowercase();
        if matches!(name.as_str(), "makefile" | "gnumakefile") || name.starts_with("makefile.") {
            return Self::HashComments;
        }
        match name.rsplit_once('.').map(|(_, ext)| ext) {
            Some("mk" | "mak") => Self::HashComments,
            Some("sh" | "bash" | "zsh" | "ksh") => Self::Shell,
            Some("fish" | "gitignore" | "dockerignore" | "npmignore" | "ignore") => Self::Globs,
            Some("yaml" | "yml") => Self::Yaml,
            Some("css") => Self::Css,
            Some("py" | "pyi" | "pyw") => Self::Python,
            Some("toml") => Self::Toml,
            Some("js" | "jsx" | "mjs" | "cjs" | "tsx") => Self::JavaScript { jsx: true },
            Some("ts" | "mts" | "cts") => Self::JavaScript { jsx: false },
            Some(
                "c" | "h" | "cc" | "hh" | "cpp" | "hpp" | "cxx" | "hxx" | "c++" | "h++" | "ipp"
                | "inl" | "cppm" | "ixx",
            ) => Self::Cxx,
            Some("go") => Self::Go,
            Some("rs") => Self::Rust,
            Some("md" | "markdown") => Self::Markdown,
            None => Self::from_shebang(text).unwrap_or(Self::Common),
            _ => Self::Common,
        }
    }

    fn from_shebang(text: &str) -> Option<Self> {
        let mut words = text
            .strip_prefix("#!")?
            .lines()
            .next()?
            .split_ascii_whitespace();
        let mut interpreter = words.next()?.rsplit('/').next()?;
        if interpreter == "env" {
            interpreter = words
                .find(|word| !word.starts_with('-') && !word.contains('='))?
                .rsplit('/')
                .next()?;
        }
        if matches!(interpreter, "sh" | "bash" | "dash" | "ksh" | "zsh") {
            return Some(Self::Shell);
        }
        let version = interpreter.strip_prefix("python")?;
        version
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.')
            .then_some(Self::Python)
    }

    // Keep byte offsets so the caller can check provenance across edits.
    pub(super) fn marker_ranges(self, text: &str) -> impl Iterator<Item = Range<usize>> {
        let mut rest = text;
        let mut interpolations = Vec::<(Literal, Nesting)>::new();
        let mut heredocs = VecDeque::<Heredoc>::new();
        let mut unquoted_body_end = 0;
        let mut js = JsContext::default();
        let mut scan_fences = self == Self::Markdown;
        let mut list_indent = 0;
        let slash_line_comments = matches!(
            self,
            Self::JavaScript { .. } | Self::Rust | Self::Cxx | Self::Go | Self::Common
        );
        let mut scan_blocks = slash_line_comments || self == Self::Css;
        std::iter::from_fn(move || {
            while let Some(ch) = rest.chars().next() {
                let start = text.len() - rest.len();
                let token = rest;
                rest = &rest[ch.len_utf8()..];
                // Quotes and comment signs in an unquoted heredoc are data.
                // Keep unquoted markers visible, including in expansions.
                if start < unquoted_body_end && ch != '[' {
                    continue;
                }
                // Redirections take effect after the command line. Keep
                // scanning arguments and other commands on that line.
                if ch == '\n' && !heredocs.is_empty() {
                    let doc = heredocs.pop_front().unwrap();
                    if let Some(tail) = doc.after_body(rest) {
                        if doc.quoted {
                            rest = tail;
                        } else {
                            unquoted_body_end = text.len() - tail.len();
                        }
                    } else {
                        heredocs.clear();
                    }
                    continue;
                }
                if scan_fences && (start == 0 || text[..start].ends_with('\n')) {
                    let (depth, line) = blockquote_prefix(token);
                    let line = list_content(line, &mut list_indent);
                    if let Some((delimiter, width, body)) = opening_fence(line) {
                        if let Some(tail) = after_fence(delimiter, width, depth, list_indent, body)
                        {
                            rest = tail;
                            continue;
                        }
                        // An unclosed example cannot hide markers. Avoid rescanning
                        // the rest of the file for each apparent opener inside it.
                        scan_fences = false;
                    }
                }
                // Comments and whitespace leave the preceding JS token in effect.
                if ch == '/' && !matches!(js.position, JsPosition::JsxText { .. }) {
                    // In unknown formats, a path like src/*.ts must not pair
                    // with the */ in a later glob such as dist/*/index.ts.
                    if scan_blocks
                        && rest.starts_with('*')
                        && (self != Self::Common
                            || start == 0
                            || text[..start].ends_with(char::is_whitespace))
                    {
                        match after_block_comment(&rest[1..], self == Self::Rust) {
                            Some(tail) => rest = tail,
                            // An unmatched /* in an unknown format may be a glob.
                            // No later opener can have a matching end either.
                            None if self == Self::Common => scan_blocks = false,
                            None => rest = "",
                        }
                        if matches!(self, Self::JavaScript { .. }) {
                            js.line_break |=
                                token[..token.len() - rest.len()].contains(js_line_break);
                        }
                        continue;
                    }
                    if slash_line_comments && rest.starts_with('/') {
                        if matches!(self, Self::JavaScript { .. }) {
                            rest = rest.split_once(js_line_break).map_or("", |(_, tail)| tail);
                            js.line_break = true;
                        } else {
                            rest = after_line(rest);
                        }
                        continue;
                    }
                }
                if let Self::JavaScript { jsx } = self {
                    if let Some(tail) = js.consume(ch, token, jsx) {
                        rest = tail;
                        continue;
                    }
                }
                // Shell backticks enclose commands even outside double quotes.
                // Only a substitution opened in a literal needs to resume it.
                if self == Self::Shell && ch == '`' {
                    if matches!(interpolations.last(), Some((_, Nesting::Backtick))) {
                        let (literal, _) = interpolations.pop().unwrap();
                        rest = literal.scan(rest, &mut interpolations);
                    }
                    continue;
                }
                if let Some((_, Nesting::Paired(open, close, depth))) = interpolations.last_mut() {
                    match ch {
                        c if c == *open => *depth += 1,
                        c if c == *close && *depth == 1 => {
                            // An array subscript can itself be followed by a slice.
                            if self == Self::Shell && c == ']' && shell_substring(rest) {
                                *open = '{';
                                *close = '}';
                                continue;
                            }
                            let (literal, _) = interpolations.pop().unwrap();
                            rest = literal.scan(rest, &mut interpolations);
                        }
                        c if c == *close => *depth -= 1,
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
                    // Keep scanning unquoted URLs in configuration values.
                    ':' if self == Self::Common
                        && rest.starts_with("//")
                        && text[..start].ends_with(|c: char| c.is_ascii_alphanumeric()) =>
                    {
                        rest = &rest[2..];
                    }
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
                    // C++ digit separators belong to the number. Start at a
                    // token boundary so u8'x' still opens a character literal.
                    '0'..='9' if self == Self::Cxx && !text[..start].ends_with(cxx_word) => {
                        rest = rest.trim_start_matches(cxx_word);
                        while let Some(group) = rest.strip_prefix('\'') {
                            if !group.starts_with(|c: char| c.is_ascii_hexdigit()) {
                                break;
                            }
                            rest = group.trim_start_matches(cxx_word);
                        }
                    }
                    // A backslash is ordinary text in a Go raw string.
                    '`' if self == Self::Go => {
                        if let Some((_, tail)) = rest.split_once('`') {
                            rest = tail;
                        }
                    }
                    // Plain shell single quotes are literal across lines.
                    // Bash $'...' still needs escape handling.
                    '\'' if self == Self::Shell && !text[..start].ends_with('$') => {
                        if let Some((_, tail)) = rest.split_once('\'') {
                            rest = tail;
                        }
                    }
                    '\'' if self == Self::Markdown
                        && text[..start].ends_with(char::is_alphanumeric)
                        && rest.starts_with(char::is_alphanumeric) => {}
                    'r' if self == Self::Rust => rest = after_raw_string(rest).unwrap_or(rest),
                    'R' if self == Self::Cxx && rest.starts_with('"') => {
                        let prefix = text[..start].rsplit(|c| !cxx_word(c)).next().unwrap();
                        if matches!(prefix, "" | "u8" | "u" | "U" | "L") {
                            rest = after_cxx_raw_string(&rest[1..]).unwrap_or(rest);
                        }
                    }
                    // A label or lifetime has no closing quote. Only a single
                    // character or an escape can start a Rust character literal.
                    '\'' if self == Self::Rust && !rest.starts_with('\\') => {
                        let mut chars = rest.chars();
                        chars.next();
                        if let Some(tail) = chars.as_str().strip_prefix('\'') {
                            rest = tail;
                        }
                    }
                    '\\' if rest.starts_with(['\\', '"', '\'', '`'])
                        || (self == Self::Shell && rest.starts_with(['(', ')', '\n'])) =>
                    {
                        rest = &rest[1..];
                    }
                    '`' if self == Self::Markdown => rest = after_code_span(token),
                    // A YAML quote only opens a string at the start of a scalar.
                    '"' | '\'' | '`'
                        if self == Self::Yaml
                            && (ch == '`' || !yaml_scalar_start(&text[..start])) => {}
                    '\'' if self == Self::Yaml => {
                        // YAML doubles apostrophes inside single-quoted scalars.
                        let mut body = rest;
                        while let Some((_, tail)) = body.split_once('\'') {
                            if let Some(more) = tail.strip_prefix('\'') {
                                body = more;
                            } else {
                                rest = tail;
                                break;
                            }
                        }
                    }
                    '"' | '\'' | '`' => {
                        let literal = Literal::open(self, &text[..start], token);
                        let body = &token[literal.delimiter.len()..];
                        rest = literal.scan(body, &mut interpolations);
                    }
                    '<' if self == Self::Shell && !text[..start].ends_with(['<', '\\']) => {
                        if let Some((doc, tail)) = Heredoc::open(token) {
                            heredocs.push_back(doc);
                            rest = tail;
                        }
                    }
                    '<' if matches!(self, Self::Markdown | Self::Common)
                        && rest.starts_with("!--") =>
                    {
                        rest = rest[3..].split_once("-->").map_or("", |(_, tail)| tail);
                    }
                    '-' if self == Self::Common && rest.starts_with("- ") => {
                        rest = after_line(rest)
                    }
                    '#' if matches!(self, Self::HashComments | Self::Python | Self::Toml)
                        || (matches!(
                            self,
                            Self::Common | Self::Globs | Self::Yaml | Self::Shell
                        ) && (start == 0 || text[..start].ends_with(char::is_whitespace)))
                        || (self == Self::Shell && shell_separator(&text[..start])) =>
                    {
                        // Leave the newline for any pending heredocs.
                        rest = rest.trim_start_matches(|c| !matches!(c, '\r' | '\n'));
                    }
                    _ => {}
                }
            }
            None
        })
    }
}

fn yaml_scalar_start(before: &str) -> bool {
    let prefix = before.trim_end_matches([' ', '\t']);
    prefix.is_empty()
        || prefix.ends_with(['\r', '\n', '[', '{', ',', ':'])
        || (prefix.len() < before.len()
            && prefix
                .strip_suffix(['-', '?'])
                .is_some_and(|s| s.is_empty() || s.ends_with(char::is_whitespace)))
}

fn cxx_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

// A slash can begin a pattern where an operand or statement is expected.
// Remember where to resume after parentheses, braces and JSX elements so
// statement blocks allow a following regex but object literals allow division.
#[derive(Default)]
struct JsContext {
    position: JsPosition,
    resume: Vec<JsPosition>,
    line_break: bool,
    type_alias_depth: Option<usize>,
}

#[derive(Clone, Copy, Default)]
enum JsPosition {
    #[default]
    Statement,
    ExpectOperand,
    AfterArrow,
    AfterValue,
    AfterDot,
    AfterControl,
    AfterFor,
    AfterExport,
    AfterDefault,
    AfterAsync,
    ModuleClause,
    DeclarationHeader,
    FunctionExpressionHeader,
    JsxTag {
        code: bool,
    },
    JsxText {
        code: bool,
    },
}

impl JsContext {
    // TSX type parameters such as <T,> and <T extends U> don't start elements.
    fn opens_jsx(tag: &str) -> bool {
        let rest = tag.trim_start_matches(js_word);
        if rest.len() == tag.len() {
            return tag.starts_with('>');
        }
        let rest = rest.trim_start();
        !rest.starts_with([',', '='])
            && !rest
                .strip_prefix("extends")
                .is_some_and(|s| s.starts_with(char::is_whitespace))
    }

    // JSX children treat apostrophes and URLs as text. Attributes can be
    // quoted, and braces in either position switch back to JavaScript.
    fn consume_jsx<'a>(&mut self, ch: char, token: &'a str) -> Option<&'a str> {
        use JsPosition::*;
        let close = match self.position {
            JsxText { .. } => token.strip_prefix("</").and_then(|tag| {
                tag.trim_start_matches(|c| js_word(c) || matches!(c, '-' | '.' | ':'))
                    .trim_start()
                    .strip_prefix('>')
            }),
            _ => token.strip_prefix("/>"),
        };
        if let Some(tail) = close {
            self.position = self.resume.pop().unwrap_or(AfterValue);
            return Some(tail);
        }
        match ch {
            '>' => {
                if let JsxTag { code } = self.position {
                    self.position = JsxText { code };
                }
            }
            '{' => {
                self.resume.push(self.position);
                self.position = ExpectOperand;
                // Template interpolations also track this brace.
                return None;
            }
            // Only literal children of <code> are explicit examples. Braced
            // expressions and nested elements have their own context.
            '[' if !matches!(self.position, JsxText { code: true }) => return None,
            '"' | '\'' if matches!(self.position, JsxTag { .. }) => return None,
            _ => {}
        }
        Some(&token[ch.len_utf8()..])
    }

    // Consume JS-specific tokens and leave quotes, braces and markers to
    // the shared scanner.
    fn consume<'a>(&mut self, ch: char, token: &'a str, jsx: bool) -> Option<&'a str> {
        use JsPosition::*;
        if ch.is_whitespace() {
            self.line_break |= js_line_break(ch);
            return None;
        }
        let line_break = std::mem::take(&mut self.line_break);
        // Unlike an expression, a type alias cannot continue with division.
        // Only end the alias at its own depth, outside object members.
        if self.type_alias_depth == Some(self.resume.len()) {
            if matches!(ch, ';' | '}') {
                self.type_alias_depth = None;
            } else if line_break
                && matches!(self.position, AfterValue)
                && !matches!(ch, '|' | '&' | '=')
            {
                self.type_alias_depth = None;
                self.position = Statement;
            }
        }
        // A method's parameter list ends in AfterValue. Like other function
        // bodies, its block starts with a statement, so a nested function
        // is a declaration. Keep division possible after the closing brace.
        if ch == '{'
            && matches!(
                self.position,
                AfterValue | AfterArrow | FunctionExpressionHeader
            )
        {
            self.resume.push(AfterValue);
            self.position = Statement;
            return None;
        }
        if matches!(self.position, AfterArrow) {
            self.position = ExpectOperand;
        }
        if jsx
            && ch == '<'
            && matches!(
                self.position,
                Statement | ExpectOperand | AfterDefault | JsxText { .. } | JsxTag { .. }
            )
            && Self::opens_jsx(&token[1..])
        {
            self.resume.push(match self.position {
                JsxTag { .. } | JsxText { .. } => self.position,
                _ => AfterValue,
            });
            let code = token
                .strip_prefix("<code")
                .is_some_and(|tail| tail.starts_with('>') || tail.starts_with(char::is_whitespace));
            self.position = JsxTag { code };
            return Some(&token[1..]);
        }
        if matches!(self.position, JsxTag { .. } | JsxText { .. }) {
            return self.consume_jsx(ch, token);
        }
        // Static imports and re-exports end at their module string. Dynamic
        // import() and import.meta are expressions and can precede division.
        if matches!(self.position, ModuleClause) && !matches!(ch, '(' | '.' | ';' | '=') {
            match ch {
                '"' | '\'' => self.position = Statement,
                '{' => {
                    self.resume.push(ModuleClause);
                    self.position = ExpectOperand;
                }
                _ => {}
            }
            return None;
        }
        // Class headers and TypeScript return types precede a statement
        // block. Keep that context through names, type arguments and calls
        // such as `extends mixin(Base)`, without skipping quotes or markers.
        if matches!(self.position, DeclarationHeader | FunctionExpressionHeader)
            && !matches!(ch, '{' | '}' | ';' | '(' | ')')
        {
            return None;
        }
        if js_word(ch) {
            let tail = token.trim_start_matches(js_word);
            let word = &token[..token.len() - tail.len()];
            // A declaration keyword on a new line ends a value or a named
            // export without a from clause. A slash can still be division.
            if line_break
                && matches!(self.position, AfterValue | AfterExport)
                && matches!(
                    word,
                    "function" | "class" | "async" | "export" | "import" | "interface" | "type"
                )
            {
                self.position = Statement;
            }
            let in_for_header = matches!(self.resume.last(), Some(AfterFor));
            let declaration = matches!(self.position, Statement | AfterExport | AfterDefault);
            self.position = match word {
                _ if matches!(self.position, AfterDot) => AfterValue,
                // A declaration resumes at a statement after its body, while
                // a function expression can be followed by division.
                "export" if matches!(self.position, Statement) => AfterExport,
                "import" if matches!(self.position, Statement) => ModuleClause,
                "from" if matches!(self.position, AfterExport) => ModuleClause,
                "type" if declaration && starts_type_alias(tail) => {
                    self.type_alias_depth = Some(self.resume.len());
                    AfterValue
                }
                "type" if matches!(self.position, AfterExport) => AfterExport,
                "interface" if declaration => DeclarationHeader,
                // An enum may also follow modifiers such as `export const`.
                "enum" if declaration || tail.trim_start().starts_with(js_word) => {
                    DeclarationHeader
                }
                "default" if matches!(self.position, AfterExport) => AfterDefault,
                "async" if declaration => AfterAsync,
                "class" | "function" if declaration || matches!(self.position, AfterAsync) => {
                    DeclarationHeader
                }
                "function" if !tail.trim_start().starts_with(':') => FunctionExpressionHeader,
                "for" => AfterFor,
                "await" if matches!(self.position, AfterFor) => AfterFor,
                "const" | "let" | "var" if in_for_header => ExpectOperand,
                // Only a for-of separator expects an iterable. An identifier
                // named `of` can instead be followed by division.
                "of" if in_for_header && matches!(self.position, AfterValue) => ExpectOperand,
                "if" | "while" | "with" | "catch" | "switch" => AfterControl,
                "else" | "do" | "try" | "finally" => Statement,
                "return" | "throw" | "case" | "typeof" | "void" | "delete" | "yield" | "await"
                | "in" | "instanceof" | "default" => ExpectOperand,
                _ => AfterValue,
            };
            return Some(tail);
        }
        self.position = match ch {
            '/' if matches!(
                self.position,
                Statement | ExpectOperand | AfterExport | AfterDefault
            ) =>
            {
                if let Some(tail) = after_regex(&token[1..]) {
                    self.position = AfterValue;
                    return Some(tail);
                }
                ExpectOperand
            }
            // Prefix and postfix operators preserve the operand position.
            '+' | '-' if token[1..].starts_with(ch) => return Some(&token[2..]),
            '=' if token.starts_with("=>") => {
                self.position = AfterArrow;
                return Some(&token[2..]);
            }
            '!' => return Some(&token[1..]),
            '(' => {
                self.resume.push(match self.position {
                    AfterControl => Statement,
                    AfterFor | DeclarationHeader | FunctionExpressionHeader => self.position,
                    _ => AfterValue,
                });
                ExpectOperand
            }
            '*' if matches!(self.position, AfterExport) => ModuleClause,
            '{' if matches!(self.position, AfterExport) => {
                // A named export can stand alone or continue with `from`.
                self.resume.push(AfterExport);
                ExpectOperand
            }
            '{' if matches!(self.position, Statement | AfterControl | DeclarationHeader) => {
                self.resume.push(Statement);
                Statement
            }
            '{' => {
                self.resume.push(AfterValue);
                ExpectOperand
            }
            ')' | '}' => match self.resume.pop() {
                Some(AfterFor) => Statement,
                position => position.unwrap_or(AfterValue),
            },
            ';' => Statement,
            '>' if self.type_alias_depth == Some(self.resume.len()) => AfterValue,
            '.' if token.starts_with("...") => {
                self.position = ExpectOperand;
                return Some(&token[3..]);
            }
            '.' => AfterDot,
            _ if "[=,:?&|+-*/%^~<>".contains(ch) => ExpectOperand,
            _ => AfterValue,
        };
        None
    }
}

fn starts_type_alias(tail: &str) -> bool {
    let name = tail.trim_start_matches([' ', '\t']);
    let rest = name.trim_start_matches(js_word);
    name.len() != rest.len() && rest.trim_start().starts_with(['=', '<'])
}

fn js_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '$')
}

fn js_line_break(ch: char) -> bool {
    matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}')
}

// A slash inside a character class or following a backslash belongs to
// the pattern, even when its neighbor would normally start a comment.
fn after_regex(text: &str) -> Option<&str> {
    let mut chars = text.chars();
    let mut in_class = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        match ch {
            _ if js_line_break(ch) => break,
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

fn after_cxx_raw_string(after_quote: &str) -> Option<&str> {
    // A raw string uses the same (at most 16 character) delimiter at both ends.
    let end = after_quote.bytes().take(17).position(|b| b == b'(')?;
    let delimiter = &after_quote[..end];
    if !delimiter
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b')' | b'\\'))
    {
        return None;
    }
    after_quote[end + 1..]
        .split_once(&format!("){delimiter}\""))
        .map(|(_, tail)| tail)
}

enum Nesting {
    Paired(char, char, usize),
    Backtick,
}

fn shell_separator(before: &str) -> bool {
    let Some(prefix) = before.strip_suffix([';', '&', '|', '(']) else {
        return false;
    };
    prefix.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0
}

struct Heredoc<'a> {
    delimiter: &'a str,
    strip_tabs: bool,
    quoted: bool,
}

impl<'a> Heredoc<'a> {
    fn open(token: &'a str) -> Option<(Self, &'a str)> {
        let rest = token.strip_prefix("<<")?;
        let strip_tabs = rest.starts_with('-');
        let word = rest
            .strip_prefix('-')
            .unwrap_or(rest)
            .trim_start_matches([' ', '\t']);
        let quote = word.chars().next()?;
        let boundary = |c: char| c.is_whitespace() || ";&|()<>".contains(c);
        let (delimiter, tail) = match quote {
            '\'' | '"' => word[1..].split_once(quote)?,
            '\\' => word[1..].split_at(word[1..].find(boundary)?),
            _ if !boundary(quote) && quote != '#' => word.split_at(word.find(boundary)?),
            _ => return None,
        };
        if delimiter.contains(['\r', '\n']) || !tail.starts_with(boundary) {
            return None;
        }
        // A left shift can also introduce a word here. Never consume
        // the beginning of a marker as part of an unquoted delimiter.
        let quoted = matches!(quote, '\'' | '"' | '\\');
        if !quoted && delimiter.contains('[') {
            return None;
        }
        Some((
            Self {
                delimiter,
                strip_tabs,
                quoted,
            },
            tail,
        ))
    }

    fn after_body(&self, mut body: &'a str) -> Option<&'a str> {
        while !body.is_empty() {
            let (line, tail) = body.split_at(body.find('\n').unwrap_or(body.len()));
            let line = line.strip_suffix('\r').unwrap_or(line);
            let line = if self.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if line == self.delimiter {
                return Some(tail);
            }
            // Leave the closing newline to start the next queued heredoc.
            body = tail.strip_prefix('\n').unwrap_or(tail);
        }
        None
    }
}

// Bash evaluates both offset and length as arithmetic. The four default
// value operators instead introduce words in the surrounding literal.
fn shell_substring(rest: &str) -> bool {
    rest.strip_prefix(':')
        .is_some_and(|offset| !offset.starts_with(['-', '=', '?', '+']))
}

fn shell_expression(parameter: &str) -> Option<(&str, Nesting)> {
    let name = parameter.strip_prefix(['#', '!']).unwrap_or(parameter);
    let rest = name.strip_prefix(['@', '*']).unwrap_or_else(|| {
        name.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
    });
    if rest.len() == name.len() {
        return None;
    }
    if rest.starts_with('[') {
        Some((rest, Nesting::Paired('[', ']', 0)))
    } else if shell_substring(rest) {
        Some((rest, Nesting::Paired('{', '}', 1)))
    } else {
        None
    }
}

struct Literal<'a> {
    delimiter: &'a str,
    multiline: bool,
    expansion: Option<char>,
    formatted: bool,
    escapes: bool,
}

impl<'a> Literal<'a> {
    fn open(syntax: Syntax, before: &str, token: &'a str) -> Self {
        let python = syntax == Syntax::Python && !token.starts_with('`');
        let triple = (python || syntax == Syntax::Toml)
            && (token.starts_with("\"\"\"") || token.starts_with("'''"));
        let expansion = match syntax {
            Syntax::JavaScript { .. } if token.starts_with('`') => Some('{'),
            // The paired delimiter scanner handles both $(...) and $((...)).
            Syntax::Shell if token.starts_with('"') => Some('('),
            _ => None,
        };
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
            multiline: triple
                || expansion.is_some()
                || (syntax == Syntax::Rust && token.starts_with('"')),
            expansion,
            formatted,
            escapes: !(syntax == Syntax::Toml && token.starts_with('\'')),
        }
    }

    // Return the opening delimiter to the code scanner. Each nested expression
    // keeps its own nesting depth and literal to resume without recursion.
    fn scan(self, text: &'a str, stack: &mut Vec<(Self, Nesting)>) -> &'a str {
        let mut chars = text.char_indices();
        while let Some((offset, ch)) = chars.next() {
            let token = &text[offset..];
            if let Some(tail) = token.strip_prefix(self.delimiter) {
                return tail;
            }
            match ch {
                '\r' | '\n' if !self.multiline => break,
                '$' if self.expansion.is_some() => {
                    let rest = chars.as_str();
                    let (body, nesting) = match self.expansion {
                        Some('{') if rest.starts_with('{') => (rest, Nesting::Paired('{', '}', 0)),
                        Some('(') if rest.starts_with('(') => (rest, Nesting::Paired('(', ')', 0)),
                        Some('(') if rest.starts_with('{') => {
                            let Some(expression) = shell_expression(&rest[1..]) else {
                                continue;
                            };
                            expression
                        }
                        _ => continue,
                    };
                    stack.push((self, nesting));
                    return body;
                }
                '`' if self.expansion == Some('(') => {
                    stack.push((self, Nesting::Backtick));
                    return chars.as_str();
                }
                '{' if self.formatted => {
                    if chars.as_str().starts_with('{') {
                        chars.next();
                    } else {
                        stack.push((self, Nesting::Paired('{', '}', 0)));
                        return token;
                    }
                }
                '\\' if self.escapes => {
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

// A Markdown code span closes with a run of exactly the opening width.
// On a mismatch consume only the opener so exposed markers remain visible.
fn after_code_span(token: &str) -> &str {
    let body = token.trim_start_matches('`');
    let width = token.len() - body.len();
    let mut rest = body;
    while let Some(offset) = rest.find(['`', '\r', '\n']) {
        let run = &rest[offset..];
        if !run.starts_with('`') {
            break;
        }
        rest = run.trim_start_matches('`');
        if run.len() - rest.len() == width {
            return rest;
        }
    }
    body
}

fn blockquote_prefix(mut line: &str) -> (usize, &str) {
    let mut depth = 0;
    loop {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 || !trimmed.starts_with('>') {
            return (depth, line);
        }
        depth += 1;
        line = trimmed[1..]
            .strip_prefix([' ', '\t'])
            .unwrap_or(&trimmed[1..]);
    }
}

// Fence indentation is relative to the list item's content column. Blank
// lines preserve that column, while a dedent ends the item.
fn list_content<'a>(line: &'a str, indent: &mut usize) -> &'a str {
    let trimmed = line.trim_start_matches(' ');
    let spaces = line.len() - trimmed.len();
    if trimmed.starts_with(['\r', '\n']) {
        return line;
    }
    if spaces <= 3 {
        let rest = trimmed.strip_prefix(['-', '+', '*']).or_else(|| {
            let suffix = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
            if (1..=9).contains(&(trimmed.len() - suffix.len())) {
                suffix.strip_prefix(['.', ')'])
            } else {
                None
            }
        });
        if let Some(rest) = rest {
            let content = rest.trim_start_matches(' ');
            if (1..=4).contains(&(rest.len() - content.len())) {
                *indent = line.len() - content.len();
                return content;
            }
        }
    }
    if spaces < *indent {
        *indent = 0;
    }
    &line[*indent..]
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

fn after_fence(
    delimiter: char,
    width: usize,
    depth: usize,
    indent: usize,
    mut body: &str,
) -> Option<&str> {
    while !body.is_empty() {
        let (line, tail) = body.split_once('\n').unwrap_or((body, ""));
        let (level, line) = blockquote_prefix(line);
        if level < depth {
            return None;
        }
        let close = line.trim_start_matches(' ');
        let spaces = line.len() - close.len();
        if spaces < indent && !close.trim().is_empty() {
            return None;
        }
        let suffix = close.trim_start_matches(delimiter);
        if level == depth
            && spaces <= indent + 3
            && close.len() - suffix.len() >= width
            && suffix.trim().is_empty()
        {
            return Some(tail);
        }
        body = tail;
    }
    None
}

//! Task-local refusal comparisons. These classifications never grant approval.
use super::{Fetch, FileCommand, FileOperand, PreparedCommand, ReplayIdentity, ResolvedOperand};
use std::{
    cell::Cell,
    collections::HashMap,
    ffi::CString,
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Effect {
    Inspect,
    List,
    Create,
    Delete,
    Patch,
    #[default]
    Opaque,
}

#[derive(Default)]
pub(crate) struct FileTargets {
    pub paths: Vec<(String, Option<ResolvedOperand>)>,
    patterns: Vec<(Option<PathBuf>, CString)>,
}

#[derive(Default)]
pub(crate) struct CommandEffects {
    pub kind: Effect,
    pub files: FileTargets,
    pub listings: FileTargets,
    pub requests: Vec<Fetch>,
    pub registry_ping: bool,
    pub node_version: bool,
    pub clang_version: bool,
    pub compiler: bool,
    pub unresolved_shell: bool,
    pub uname: bool,
    pub root_pwd: bool,
}

fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    (name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
        && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    .then_some((name, value))
}

const MAX_SHELL_DEPTH: usize = 16;
const MAX_ALTERNATIVES: usize = 8;

// Subshells inherit bindings but cannot change the enclosing shell.
type Variables = Rc<HashMap<String, Vec<String>>>;

struct ShellCommand<'a> {
    directories: Vec<Option<PathBuf>>,
    words: Vec<String>,
    redirects: Vec<String>,
    subshells: Vec<(&'a str, Variables)>,
    unresolved: bool,
}

struct ShellContext<'a> {
    positional: &'a [String],
    // Native zsh keeps scalar expansions intact by default.
    split_fields: bool,
    directories: Vec<Option<PathBuf>>,
    values: Variables,
    depth: usize,
}

// Keep both outcomes of cd without enumerating exponentially many paths.
// An unknown directory falls back to filename matching across directories.
fn merge_directories(
    mut paths: Vec<Option<PathBuf>>,
    other: Vec<Option<PathBuf>>,
) -> Vec<Option<PathBuf>> {
    for path in other {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if paths.len() > MAX_ALTERNATIVES || paths.contains(&None) {
        return vec![None];
    }
    paths
}

// Groups and command substitutions start their own quoting context.
// Locate the end without treating inner operators as outer ones.
fn subshell_end(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    end: char,
    depth: usize,
) -> Option<usize> {
    if depth >= MAX_SHELL_DEPTH {
        return None;
    }
    let mut quote = None;
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                chars.next()?;
            }
            _ if c == end && quote.is_none() => return Some(i),
            '\'' | '"' if quote.is_none() || quote == Some(c) => {
                quote = if quote.is_none() { Some(c) } else { None };
            }
            '$' if quote != Some('\'') && chars.next_if(|&(_, c)| c == '(').is_some() => {
                subshell_end(chars, ')', depth + 1)?;
            }
            '(' if quote.is_none() => {
                subshell_end(chars, ')', depth + 1)?;
            }
            '`' if quote != Some('\'') => {
                subshell_end(chars, '`', depth + 1)?;
            }
            _ => {}
        }
    }
    None
}

// Separate operators before shlex removes quoting. NUL cannot appear in
// argv, so it can mark expandable dollars and redirection operators.
fn shell_commands<'a>(
    arg: &'a str,
    in_shell: bool,
    context: ShellContext<'a>,
    remaining: &'a Cell<usize>,
) -> impl Iterator<Item = ShellCommand<'a>> + 'a {
    let ShellContext {
        positional,
        split_fields,
        mut directories,
        mut values,
        ..
    } = context;
    let mut chars = arg.char_indices().peekable();
    let mut skipped_success = Vec::new();
    let mut skipped_failure = Vec::new();
    std::iter::from_fn(move || {
        chars.peek()?;
        let mut budget = remaining.get();
        let mut command = String::new();
        let mut subshells = Vec::new();
        let mut unresolved = false;
        let mut quote = None;
        let mut conditional = None;
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' if quote != Some('\'') => {
                    command.push(c);
                    let Some((_, escaped)) = chars.next() else {
                        unresolved = true;
                        break;
                    };
                    command.push(escaped);
                }
                '\'' | '"' if quote.is_none() || quote == Some(c) => {
                    quote = if quote.is_none() { Some(c) } else { None };
                    command.push(c);
                }
                ';' | '\n' | '&' | '|' if quote.is_none() => {
                    if matches!(c, '&' | '|') && chars.next_if(|&(_, next)| next == c).is_some() {
                        conditional = Some(c);
                        while chars
                            .next_if(|&(_, c)| matches!(c, ' ' | '\t' | '\n'))
                            .is_some()
                        {}
                    }
                    break;
                }
                '>' | '<' if quote.is_none() => command.push_str(" \0> "),
                '(' if in_shell && quote.is_none() => {
                    let Some(stop) = subshell_end(&mut chars, ')', 0) else {
                        unresolved = true;
                        break;
                    };
                    // Unlike a substitution, a group contributes no word
                    // to the parent. Its redirections still belong here.
                    subshells.push((&arg[i + 1..stop], values.clone()));
                }
                ')' if in_shell && quote.is_none() => {
                    unresolved = true;
                    break;
                }
                '$' | '`' if quote != Some('\'') => {
                    command.push('\0');
                    let (start, end) = if c == '`' {
                        (i + 1, '`')
                    } else if chars.next_if(|&(_, next)| next == '(').is_some() {
                        (i + 2, ')')
                    } else {
                        // Preserve unquoted expansions through shlex. Literal
                        // and double-quoted whitespace must stay in the word.
                        if split_fields && quote.is_none() {
                            command.push(':');
                        }
                        continue;
                    };
                    let Some(stop) = subshell_end(&mut chars, end, 0) else {
                        unresolved = true;
                        break;
                    };
                    subshells.push((&arg[start..stop], values.clone()));
                    // The output is unknown even when the effects are known.
                    command.push_str("()");
                }
                _ => command.push(c),
            }
        }
        let mut words = Vec::new();
        let mut redirects = Vec::new();
        let mut redirect = false;
        let mut assigning = true;
        let conditional_assignment = !skipped_success.is_empty() || !skipped_failure.is_empty();
        let tokens = shlex::split(&command);
        unresolved |= tokens.is_none();
        for word in tokens.unwrap_or_default() {
            if word == "\0>" {
                redirect = true;
                continue;
            }
            let is_target = std::mem::take(&mut redirect);
            let split = !(is_target || assigning && assignment(&word).is_some());
            if split && word.contains("\0:") && values.contains_key("IFS") {
                // A script-specific field separator can change every operand.
                unresolved = true;
            }
            let forwarded = word.strip_prefix("\0:").or_else(|| word.strip_prefix('\0'));
            if matches!(forwarded, Some("@" | "{@}" | "*" | "{*}")) {
                // Conservatively retain each forwarded operand, including
                // when the shell may join them into a single word.
                for value in positional.iter().skip(1) {
                    let Some(remaining) = budget.checked_sub(value.len() + 1) else {
                        unresolved = true;
                        break;
                    };
                    budget = remaining;
                    if is_target {
                        redirects.push(value.clone());
                    } else if word.starts_with("\0:") {
                        words.extend(
                            value
                                .split([' ', '\t', '\n'])
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned),
                        );
                    } else {
                        words.push(value.clone());
                    }
                }
                assigning = false;
                continue;
            }
            let expanded = if word.contains('\0') {
                substitute(&word, &values, &directories, positional, &mut budget, split)
            } else {
                None
            };
            let variants = expanded.unwrap_or_else(|| vec![word]);
            if is_target {
                redirects.extend(variants);
                continue;
            }
            if assigning {
                let Some(first) = variants.first() else {
                    continue;
                };
                if let Some((name, _)) = assignment(first) {
                    // The short-circuited path retains the earlier binding.
                    // A later unconditional assignment replaces both outcomes.
                    let values = Rc::make_mut(&mut values);
                    let possible = values.entry(name.to_owned()).or_default();
                    if !conditional_assignment {
                        possible.clear();
                    }
                    for word in &variants {
                        let Some((_, value)) = assignment(word) else {
                            continue;
                        };
                        if value.contains(['\0', '`']) {
                            possible.clear();
                            break;
                        }
                        if !possible.iter().any(|v| v == value) {
                            if possible.len() >= MAX_ALTERNATIVES {
                                unresolved = true;
                                break;
                            }
                            possible.push(value.to_owned());
                        }
                    }
                } else {
                    assigning = first == "export";
                }
            }
            words.extend(variants);
        }
        // A failed cd leaves the directory unchanged. Short-circuited
        // branches rejoin at the next applicable operator or list boundary.
        remaining.set(budget);
        let before = std::mem::take(&mut directories);
        let success = if words.first().is_some_and(|word| word == "cd") {
            before
                .iter()
                .map(|dir| change_directory(dir.as_deref(), &words[1..]))
                .collect()
        } else {
            before.clone()
        };
        let success = merge_directories(success, std::mem::take(&mut skipped_success));
        let failure = merge_directories(before.clone(), std::mem::take(&mut skipped_failure));
        directories = match conditional {
            Some('&') => {
                skipped_failure = failure;
                success
            }
            Some('|') => {
                skipped_success = success;
                failure
            }
            _ => merge_directories(success, failure),
        };
        Some(ShellCommand {
            directories: before,
            words,
            redirects,
            subshells,
            unresolved,
        })
    })
}

// Only substitute the tracked PWD, literal assignments and arguments
// supplied after -c's command string, starting with the shell's $0.
// Never consult the process environment or execute shell expressions.
fn substitute(
    word: &str,
    values: &Variables,
    directories: &[Option<PathBuf>],
    positional: &[String],
    budget: &mut usize,
    split: bool,
) -> Option<Vec<String>> {
    let mut rest = word;
    let mut results = vec![String::new()];
    while let Some((prefix, tail)) = rest.split_once('\0') {
        let unquoted = tail.strip_prefix(':');
        let tail = unquoted.unwrap_or(tail);
        let (name, suffix) = if let Some(braced) = tail.strip_prefix('{') {
            braced.split_once('}')?
        } else if tail.starts_with(|c: char| c.is_ascii_digit()) {
            tail.split_at(1)
        } else {
            let end = tail
                .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
                .unwrap_or(tail.len());
            tail.split_at(end)
        };
        let pwd;
        let alternatives = match name.parse::<usize>() {
            Ok(index) => std::slice::from_ref(positional.get(index)?),
            Err(_) if name == "PWD" => {
                let [Some(path)] = directories else {
                    return None;
                };
                pwd = path.to_str()?.to_owned();
                std::slice::from_ref(&pwd)
            }
            Err(_) => values.get(name)?.as_slice(),
        };
        if alternatives.is_empty() || results.len() * alternatives.len() > MAX_ALTERNATIVES {
            return None;
        }
        // Mark field boundaries only inside unquoted values, so prefixes
        // and suffixes attach to the first and last field respectively.
        let append = |result: &mut String, value: &str| {
            result.push_str(prefix);
            if split && unquoted.is_some() {
                result.extend(value.chars().map(|c| match c {
                    ' ' | '\t' | '\n' => '\0',
                    _ => c,
                }));
            } else {
                result.push_str(value);
            }
        };
        // Bound both the number of combinations and the bytes copied.
        let count = results.len();
        for value in alternatives.iter().skip(1) {
            for index in 0..count {
                *budget = budget.checked_sub(results[index].len() + prefix.len() + value.len())?;
                let mut result = results[index].clone();
                append(&mut result, value);
                results.push(result);
            }
        }
        for result in &mut results[..count] {
            *budget = budget.checked_sub(alternatives[0].len())?;
            append(result, &alternatives[0]);
        }
        rest = suffix;
    }
    for result in &mut results {
        result.push_str(rest);
    }
    if results.iter().any(|s| s.contains('\0')) {
        let fields = results
            .iter()
            .flat_map(|s| s.split('\0'))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Some(fields.collect());
    }
    Some(results)
}

fn join_path(directory: Option<&Path>, file: &str) -> Option<PathBuf> {
    let path = if Path::new(file).is_absolute() {
        PathBuf::from(file)
    } else {
        directory?.join(file)
    };
    (path.as_os_str().len() < libc::PATH_MAX as usize).then_some(path)
}

fn change_directory(directory: Option<&Path>, args: &[String]) -> Option<PathBuf> {
    let dir = match args {
        [dir] => dir,
        [option, dir] if matches!(option.as_str(), "--" | "-L" | "-P") => dir,
        _ => return None,
    };
    if dir.is_empty() || dir.starts_with('-') || dir.contains(['\0', '~', '*', '?', '[', '`']) {
        return None;
    }
    join_path(directory, dir)
}

fn version_flag(arg: &str) -> bool {
    matches!(arg, "--version" | "-v")
}

fn path_operands<'a>(args: &'a [String], flags: &[u8]) -> Option<&'a [String]> {
    let n = FileOperand::short_options(args, &['-'], flags);
    let terminated = args.get(n).is_some_and(|s| s == "--");
    let files = &args[n + usize::from(terminated)..];
    (terminated || files.iter().all(|s| !s.starts_with('-'))).then_some(files)
}

fn grep_files(args: &[String]) -> Option<&[String]> {
    // The first operand is the pattern.
    path_operands(args, b"EFGHiIlnosvwx")?.get(1..)
}

const LS_FLAGS: &[u8] = b"1alAFhdtr";

impl PreparedCommand {
    // A reviewed inspection can be independent of a denial even when its
    // flags or paths don't qualify for routine approval. Parse only forms
    // with known operands. In particular, don't accept recursive searches.
    fn inspection_files(&self) -> Option<&[String]> {
        let args = &self.argv[1..];
        // Only the installed Node binary with a single version switch.
        // A wrapper or additional option can run project code.
        if self.executable.starts_with("/opt/homebrew/Cellar/node")
            && self.executable.ends_with("bin/node")
            && (self.invocation == Path::new("/opt/homebrew/bin/node")
                || self.invocation == self.executable)
            && matches!(args, [flag] if version_flag(flag))
        {
            return Some(&[]);
        }
        let flags: &[u8] = match self.executable.to_str()? {
            "/bin/echo" | "/bin/pwd" | "/usr/bin/true" | "/usr/bin/false" => return Some(&[]),
            "/usr/bin/uname"
                if FileOperand::short_options(args, &['-'], b"amnprsv") == args.len() =>
            {
                return Some(&[]);
            }
            "/bin/cat" => b"benstuv",
            "/bin/test" => match args {
                [flag, _]
                    if matches!(
                        flag.as_str(),
                        "-d" | "-e" | "-f" | "-h" | "-L" | "-r" | "-s" | "-w" | "-x"
                    ) =>
                {
                    return Some(&args[1..]);
                }
                _ => return None,
            },
            "/usr/bin/stat" => b"",
            "/usr/bin/clang" if matches!(args, [flag] if flag == "--version") => return Some(&[]),
            "/usr/bin/wc" => b"clmw",
            "/usr/bin/head" | "/usr/bin/tail" => {
                if matches!(args, [flag, n, ..] if matches!(flag.as_str(), "-n" | "-c") && n.parse::<usize>().is_ok())
                {
                    return Some(&args[2..]);
                }
                b"qv"
            }
            "/usr/bin/grep" => return grep_files(args),
            "/usr/bin/cmp" => b"lsx",
            "/bin/ls" => LS_FLAGS,
            _ => return None,
        };
        path_operands(args, flags)
    }

    fn file_effects(&self) -> (Effect, &[String]) {
        if self.fetch.is_some() {
            return (Effect::Inspect, &[]);
        }
        let args = &self.argv[1..];
        if self.broker || self.loopback.is_some() || self.local_dev.is_some() {
            return (Effect::Opaque, args);
        }
        if let Some(paths) = self.routine() {
            let kind = if self.creates_paths() {
                Effect::Create
            } else {
                Effect::Inspect
            };
            return (kind, paths);
        }
        if let Some(paths) = self.inspection_files() {
            return (Effect::Inspect, paths);
        }
        let (kind, flags): (_, &[u8]) = match self.executable.to_str() {
            Some("/bin/rm") => (Effect::Delete, b"fi"),
            Some("/bin/mkdir") => (Effect::Create, b"p"),
            _ => return (Effect::Opaque, args),
        };
        path_operands(args, flags).map_or((Effect::Opaque, args), |paths| (kind, paths))
    }

    pub(super) fn command_effects(
        &self,
        identity: &ReplayIdentity,
        resolve: impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> CommandEffects {
        let (kind, paths) = self.file_effects();
        let mut effects = CommandEffects {
            kind,
            ..Default::default()
        };
        let argv = &self.argv[identity.program..];
        // Use the same source/output positions for a new object and a
        // reviewed overwrite. Neither -c nor -o denotes a file.
        if let Some(build) = identity
            .operand
            .as_ref()
            .filter(|op| op.command == FileCommand::ObjectBuild)
        {
            effects.compiler = true;
            effects.files.record_file(&argv[1 + build.index], &resolve);
            effects.files.record_file(&argv[3 + build.index], &resolve);
            return effects;
        }
        effects.compiler = kind == Effect::Inspect
            && self.executable == Path::new("/usr/bin/clang")
            && argv.get(1).is_some_and(|arg| arg == "-fsyntax-only");
        // The positional arguments are data for this script. Recording each
        // independently would apply it in the launch directory even after cd.
        let mut wrapped_npm = false;
        // Share the tool argument size limit across nested shells.
        let remaining = Cell::new(1024 * 1024);
        if let Some((script, positional)) = identity
            .shell
            .as_ref()
            .and_then(|shell| shell.command)
            .and_then(|index| argv[1 + index..].split_first())
        {
            effects.record_words(
                script,
                Some(ShellContext {
                    positional,
                    split_fields: !Path::new(&argv[0]).ends_with("zsh"),
                    directories: vec![Some(self.root.clone())],
                    values: Variables::default(),
                    depth: 0,
                }),
                &resolve,
                &mut wrapped_npm,
                &remaining,
            );
            return effects;
        }
        let directory_command = if self.executable == Path::new("/usr/bin/env") {
            CommandEffects::shell_program(argv)
                .split_first()
                .map(|(program, args)| (Path::new(program), args))
        } else {
            Some((self.executable.as_path(), &argv[1..]))
        };
        if directory_command.is_some_and(|(program, args)| {
            effects.record_directory_inspection(program, args, &[], &resolve)
        }) || effects.record_registry_probe(argv)
        {
            return effects;
        }
        effects.node_version = Path::new(&argv[0]).ends_with("node")
            && argv.get(1).is_some_and(|arg| version_flag(arg));
        effects.clang_version = Path::new(&argv[0]).ends_with("clang")
            && argv.get(1).is_some_and(|arg| arg == "--version");
        effects.uname = self.executable == Path::new("/usr/bin/uname");
        for path in paths {
            if kind == Effect::Opaque {
                if effects.record_url(path) {
                    continue;
                }
                effects.record_words(path, None, &resolve, &mut wrapped_npm, &remaining);
            }
            effects.files.record_file(path, &resolve);
        }
        effects
    }
}

impl CommandEffects {
    pub(crate) fn may_read_files(&self) -> bool {
        // A refused object build protects its explicit operands. A refused
        // inspection or unknown script can instead prohibit a file read.
        self.unresolved_shell
            || (self.kind == Effect::Inspect || self.kind == Effect::Opaque && !self.compiler)
                && (!self.files.paths.is_empty() || !self.files.patterns.is_empty())
    }

    fn shell_program(mut words: &[String]) -> &[String] {
        while let Some((word, rest)) = words.split_first() {
            if assignment(word).is_none()
                && !matches!(
                    word.as_str(),
                    "exec" | "command" | "env" | "/usr/bin/env" | "--"
                )
            {
                break;
            }
            words = rest;
        }
        words
    }

    // Direct and wrapped probes have a network target. Neither the program
    // nor its subcommand and retry options are workspace file operands.
    fn record_registry_probe(&mut self, words: &[String]) -> bool {
        let Some((program, args)) = Self::shell_program(words).split_first() else {
            return false;
        };
        if !Path::new(program).ends_with("npm") {
            return false;
        }
        self.registry_ping |= args.iter().any(|arg| arg == "ping");
        let mut options = args.iter();
        while let Some(arg) = options.next() {
            if arg == "--registry" {
                options.next();
            } else if !arg.starts_with('-') {
                if arg != "ping" {
                    return false;
                }
                for word in words {
                    self.record_url(word);
                }
                return true;
            }
        }
        false
    }

    // A shell can both list a directory and read a file. Keep the targets
    // separate so only the read can block a build through implicit includes.
    fn record_directory_inspection(
        &mut self,
        program: &Path,
        args: &[String],
        directories: &[Option<PathBuf>],
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> bool {
        if program.ends_with("pwd") {
            self.root_pwd |= directories.is_empty()
                || directories.iter().flatten().any(|dir| {
                    resolve(dir.to_str().unwrap())
                        .is_some_and(|dir| resolve(".").is_some_and(|root| dir.matches(&root)))
                });
        }
        if program != Path::new("ls") && program != Path::new("/bin/ls") {
            return false;
        }
        let paths = path_operands(args, LS_FLAGS);
        let mut record = |path: &str| {
            // Direct argv is literal. Only a shell can expand a pattern.
            if directories.is_empty() {
                self.listings.record_file(path, resolve);
            }
            for directory in directories {
                // An unknown cwd can refer to any directory, but it is
                // still a listing rather than a read of every file.
                let path = if directory.is_none() && path == "." {
                    "*"
                } else {
                    path
                };
                self.listings
                    .record_shell_file(directory.as_deref(), path, resolve);
            }
        };
        if matches!(paths, Some([])) || args.iter().all(|arg| arg.starts_with('-')) {
            record(".");
        }
        if let Some(paths) = paths {
            for path in paths {
                record(path);
            }
            return true;
        }
        // Unknown flags still require the conservative operand scan.
        false
    }
}

impl FileTargets {
    fn record_file(&mut self, path: &str, resolve: &impl Fn(&str) -> Option<ResolvedOperand>) {
        if !path.is_empty() && path.len() < libc::PATH_MAX as usize {
            self.paths.push((path.to_owned(), resolve(path)));
        }
    }

    // Never run a shell or enumerate the workspace to expand a refused
    // operand. Retain a filename pattern and scope it to the known parent.
    fn record_shell_file(
        &mut self,
        directory: Option<&Path>,
        file: &str,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) {
        let path = join_path(directory, file);
        if let Some(path) = &path {
            let path = path.to_str().unwrap();
            if !path.contains(['\0', '`']) {
                // Keep the literal identity too. Quotes or shell options
                // may have suppressed filename expansion.
                self.record_file(path, resolve);
                if !file.contains(['*', '?', '[']) {
                    return;
                }
            }
        }
        let Some(name) = Path::new(file).file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let parent = path
            .as_deref()
            .and_then(Path::parent)
            .and_then(Path::to_str)
            .filter(|p| !p.contains(['\0', '`', '*', '?', '[']))
            .and_then(resolve)
            .map(|p| PathBuf::from(p.path));
        let pattern = if name.contains(['\0', '`']) || name.len() >= libc::PATH_MAX as usize {
            "*"
        } else {
            name
        };
        self.patterns.push((parent, CString::new(pattern).unwrap()));
    }

    pub(crate) fn overlaps(
        &self,
        target: &Path,
        resolved: Option<&ResolvedOperand>,
        same: impl Fn(&str) -> bool,
    ) -> bool {
        self.matches_pattern(target)
            || resolved.is_some_and(|file| self.matches_pattern(Path::new(&file.path)))
            || self.paths.iter().any(|(path, prior)| {
                same(path)
                    || prior.as_ref().is_some_and(|left| {
                        same(&left.path) || resolved.is_some_and(|right| left.matches(right))
                    })
            })
    }

    fn matches_pattern(&self, target: &Path) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let Some(name) = target
            .file_name()
            .and_then(|s| CString::new(s.as_encoded_bytes()).ok())
        else {
            return false;
        };
        self.patterns.iter().any(|(parent, pattern)| {
            if parent
                .as_deref()
                .is_some_and(|dir| Some(dir) != target.parent())
            {
                return false;
            }
            // SAFETY: both strings remain NUL-terminated for the call.
            unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), libc::FNM_NOESCAPE) == 0 }
        })
    }
}

impl CommandEffects {
    fn record_url(&mut self, word: &str) -> bool {
        // Split only a literal shell assignment or curl's URL option.
        // An '=' inside a URL (including its query) belongs to the request.
        let value = word
            .strip_prefix("--url=")
            .or_else(|| assignment(word).map(|(_, value)| value))
            .unwrap_or(word);
        if let Ok(url) = Fetch::parse(value) {
            self.requests.push(url);
            return true;
        }
        false
    }

    // Extract literal effects for refusal matching only. The submitted
    // argument and the directory used to launch the command never change.
    fn record_words(
        &mut self,
        arg: &str,
        shell: Option<ShellContext<'_>>,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
        npm: &mut bool,
        remaining: &Cell<usize>,
    ) {
        let in_shell = shell.is_some();
        let context = shell.unwrap_or_else(|| ShellContext {
            positional: &[],
            split_fields: false,
            directories: vec![Some(PathBuf::new())],
            values: Variables::default(),
            depth: 0,
        });
        let ShellContext {
            positional,
            split_fields,
            depth,
            ..
        } = context;
        for (i, command) in shell_commands(arg, in_shell, context, remaining).enumerate() {
            if in_shell {
                self.unresolved_shell |= command.unresolved;
                for (script, values) in command.subshells {
                    if depth >= MAX_SHELL_DEPTH {
                        self.unresolved_shell = true;
                        return;
                    }
                    let child = ShellContext {
                        positional,
                        split_fields,
                        directories: command.directories.clone(),
                        values,
                        depth: depth + 1,
                    };
                    self.record_words(script, Some(child), resolve, &mut false, remaining);
                }
            }
            if i > 0 {
                *npm = false;
            }
            let record_file = |effects: &mut Self, file: &str| {
                for directory in &command.directories {
                    effects
                        .files
                        .record_shell_file(directory.as_deref(), file, resolve);
                }
            };
            for path in command.redirects {
                record_file(self, &path);
            }
            let words = command.words;
            if words.first().is_some_and(|word| word == "cd") {
                continue;
            }
            if in_shell {
                let Some((program, args)) = Self::shell_program(&words).split_first() else {
                    continue;
                };
                if self.record_directory_inspection(
                    Path::new(program),
                    args,
                    &command.directories,
                    resolve,
                ) || self.record_registry_probe(&words)
                {
                    continue;
                }
                let executable = match program.as_str() {
                    "sh" | "bash" | "zsh" => Path::new("/bin/sh"),
                    _ => Path::new(program),
                };
                if let Some((script, positional)) = FileOperand::shell_options(executable, args)
                    .and_then(|shell| shell.command)
                    .and_then(|index| args.get(index..)?.split_first())
                {
                    if depth >= MAX_SHELL_DEPTH {
                        self.unresolved_shell = true;
                        return;
                    }
                    let child = ShellContext {
                        positional,
                        split_fields: !Path::new(program).ends_with("zsh"),
                        directories: command.directories,
                        values: Variables::default(),
                        depth: depth + 1,
                    };
                    self.record_words(script, Some(child), resolve, &mut false, remaining);
                    continue;
                }
                // Redirections are already recorded. Separate printed data
                // and search patterns from known file operands.
                let files = match program.as_str() {
                    "printf" | "/usr/bin/printf" | "echo" | "/bin/echo" => continue,
                    "cat" | "/bin/cat" => path_operands(args, b"benstuv"),
                    "grep" | "/usr/bin/grep" => grep_files(args),
                    _ => None,
                };
                if let Some(files) = files {
                    for file in files {
                        record_file(self, file);
                    }
                    continue;
                }
            }
            let mut node = false;
            let mut clang = false;
            for word in words {
                if self.record_url(&word) {
                    continue;
                }
                if *npm && word == "ping" {
                    self.registry_ping = true;
                } else if node && version_flag(&word) {
                    self.node_version = true;
                } else if clang && word == "--version" {
                    self.clang_version = true;
                } else if !word.starts_with('-') && !word.contains("://") {
                    let file = assignment(&word).map_or(word.as_str(), |(_, value)| value);
                    if in_shell || file != arg {
                        record_file(self, file);
                    }
                }
                // Options and their values may separate npm from its subcommand,
                // in a shell string or across a wrapper's separate arguments.
                *npm |= Path::new(&word).ends_with("npm");
                self.uname |= Path::new(&word).ends_with("uname");
                node = Path::new(&word).ends_with("node");
                clang = Path::new(&word).ends_with("clang");
            }
        }
    }
}

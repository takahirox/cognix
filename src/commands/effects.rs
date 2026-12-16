//! Task-local refusal comparisons. These classifications never grant approval.
use super::{Fetch, FileOperand, PreparedCommand, ReplayIdentity, ResolvedOperand};
use std::{
    collections::HashMap,
    ffi::CString,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Effect {
    Inspect,
    Create,
    Delete,
    Patch,
    #[default]
    Opaque,
}

#[derive(Default)]
pub(crate) struct CommandEffects {
    pub kind: Effect,
    pub targets: Vec<(String, Option<ResolvedOperand>)>,
    patterns: Vec<(Option<PathBuf>, CString)>,
    pub requests: Vec<Fetch>,
    pub registry_ping: bool,
    pub node_version: bool,
    pub clang_version: bool,
    pub uname: bool,
    pub root_pwd: bool,
}

fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    (name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
        && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    .then_some((name, value))
}

struct ShellCommand {
    directory: Option<PathBuf>,
    words: Vec<String>,
    redirects: Vec<String>,
}

// Separate operators before shlex removes quoting. NUL cannot appear in
// argv, so it can mark expandable dollars and redirection operators.
fn shell_commands<'a>(
    arg: &'a str,
    positional: &'a [String],
    root: &Path,
) -> impl Iterator<Item = ShellCommand> + 'a {
    let mut chars = arg.chars().peekable();
    let mut values = HashMap::new();
    let mut directory = Some(root.to_owned());
    values.insert("PWD".to_owned(), root.to_str().unwrap().to_owned());
    // Bound cumulative substitutions to the tool argument size limit.
    let mut budget: usize = 1024 * 1024;
    std::iter::from_fn(move || {
        chars.peek()?;
        let mut command = String::new();
        let mut quote = None;
        while let Some(c) = chars.next() {
            match c {
                '\\' if quote != Some('\'') => {
                    command.push(c);
                    command.push(chars.next()?);
                }
                '\'' | '"' if quote.is_none() || quote == Some(c) => {
                    quote = if quote.is_none() { Some(c) } else { None };
                    command.push(c);
                }
                ';' | '\n' | '&' | '|' if quote.is_none() => break,
                '>' | '<' if quote.is_none() => command.push_str(" \0> "),
                '$' if quote != Some('\'') => command.push('\0'),
                _ => command.push(c),
            }
        }
        let mut words = Vec::new();
        let mut redirects = Vec::new();
        let mut redirect = false;
        let mut assigning = true;
        for mut word in shlex::split(&command).unwrap_or_default() {
            if word == "\0>" {
                redirect = true;
                continue;
            }
            let is_target = std::mem::take(&mut redirect);
            if matches!(word.as_str(), "\0@" | "\0{@}" | "\0*" | "\0{*}") {
                // Conservatively retain each forwarded operand, including
                // when the shell may join them into a single word.
                for value in positional.iter().skip(1) {
                    let Some(remaining) = budget.checked_sub(value.len() + 1) else {
                        break;
                    };
                    budget = remaining;
                    if is_target {
                        redirects.push(value.clone());
                    } else {
                        words.push(value.clone());
                    }
                }
                assigning = false;
                continue;
            }
            if word.contains('\0') {
                if let Some(expanded) = substitute(&word, &values, positional, &mut budget) {
                    word = expanded;
                }
            }
            if is_target {
                redirects.push(word);
                continue;
            }
            if assigning {
                if let Some((name, value)) = assignment(&word) {
                    if value.contains(['\0', '`']) {
                        values.remove(name);
                    } else {
                        values.insert(name.to_owned(), value.to_owned());
                    }
                } else {
                    assigning = word == "export";
                }
            }
            words.push(word);
        }
        let command = ShellCommand {
            directory: directory.clone(),
            words,
            redirects,
        };
        if command.words.first().is_some_and(|word| word == "cd") {
            directory = change_directory(directory.as_deref(), &command.words[1..]);
            values.remove("PWD");
            if let Some(path) = &directory {
                values.insert("PWD".to_owned(), path.to_str().unwrap().to_owned());
            }
        }
        Some(command)
    })
}

// Only substitute the tracked PWD, literal assignments and arguments
// supplied after -c's command string, starting with the shell's $0.
// Never consult the process environment or execute shell expressions.
fn substitute(
    word: &str,
    values: &HashMap<String, String>,
    positional: &[String],
    budget: &mut usize,
) -> Option<String> {
    let mut rest = word;
    let mut result = String::new();
    while let Some((prefix, tail)) = rest.split_once('\0') {
        result.push_str(prefix);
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
        let value = match name.parse::<usize>() {
            Ok(index) => positional.get(index)?,
            Err(_) => values.get(name)?,
        };
        *budget = budget.checked_sub(value.len())?;
        result.push_str(value);
        rest = suffix;
    }
    result.push_str(rest);
    Some(result)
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
            "/bin/ls" => b"1alAFhd",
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
        // The positional arguments are data for this script. Recording each
        // independently would apply it in the launch directory even after cd.
        let mut wrapped_npm = false;
        if let Some((script, positional)) = identity
            .shell
            .as_ref()
            .and_then(|shell| shell.command)
            .and_then(|index| argv[1 + index..].split_first())
        {
            effects.record_words(
                script,
                Some((positional, &self.root)),
                &resolve,
                &mut wrapped_npm,
            );
            return effects;
        }
        effects.record_directory_inspection(argv, Some(Path::new("")), &resolve);
        // A probe has a network target. Its subcommand and retry options
        // are not workspace paths, even if a file has the same spelling.
        let npm = Path::new(&argv[0]).ends_with("npm");
        let ping = npm
            && argv[1..]
                .iter()
                .find(|s| !s.starts_with('-'))
                .is_some_and(|s| s == "ping");
        effects.registry_ping = npm && argv.iter().any(|s| s == "ping");
        effects.node_version = Path::new(&argv[0]).ends_with("node")
            && argv.get(1).is_some_and(|arg| version_flag(arg));
        effects.clang_version = Path::new(&argv[0]).ends_with("clang")
            && argv.get(1).is_some_and(|arg| arg == "--version");
        effects.uname = self.executable == Path::new("/usr/bin/uname");
        for path in paths {
            if kind == Effect::Opaque {
                if effects.record_url(path) || ping {
                    continue;
                }
                effects.record_words(path, None, &resolve, &mut wrapped_npm);
            }
            effects.record_file(path, &resolve);
        }
        effects
    }
}

impl CommandEffects {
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

    // Explicit ls operands are collected with the other files. For implicit
    // listings snapshot the current directory, keeping pwd distinct from ls.
    fn record_directory_inspection(
        &mut self,
        words: &[String],
        directory: Option<&Path>,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) {
        let Some(directory) = directory else { return };
        let Some((program, args)) = Self::shell_program(words).split_first() else {
            return;
        };
        let program = Path::new(program);
        if program.ends_with("ls") && args.iter().all(|arg| arg.starts_with('-')) {
            self.record_file(directory.join(".").to_str().unwrap(), resolve);
        } else if program.ends_with("pwd") {
            self.root_pwd |= directory.as_os_str().is_empty()
                || resolve(directory.to_str().unwrap())
                    .is_some_and(|dir| resolve(".").is_some_and(|root| dir.matches(&root)));
        }
    }

    fn record_file(&mut self, path: &str, resolve: &impl Fn(&str) -> Option<ResolvedOperand>) {
        if !path.is_empty() && path.len() < libc::PATH_MAX as usize {
            self.targets.push((path.to_owned(), resolve(path)));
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

    pub(crate) fn matches_pattern(&self, target: &Path) -> bool {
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
        shell: Option<(&[String], &Path)>,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
        npm: &mut bool,
    ) {
        let (positional, root) = shell.unwrap_or((&[], Path::new("")));
        for (i, command) in shell_commands(arg, positional, root).enumerate() {
            if i > 0 {
                *npm = false;
            }
            let directory = command.directory.as_deref();
            for path in command.redirects {
                self.record_shell_file(directory, &path, resolve);
            }
            let words = command.words;
            if words.first().is_some_and(|word| word == "cd") {
                continue;
            }
            if shell.is_some() {
                self.record_directory_inspection(&words, directory, resolve);
                let Some((program, args)) = Self::shell_program(&words).split_first() else {
                    continue;
                };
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
                        self.record_shell_file(directory, file, resolve);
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
                    if shell.is_some() || file != arg {
                        self.record_shell_file(directory, file, resolve);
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

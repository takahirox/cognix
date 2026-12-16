//! Task-local refusal comparisons. These classifications never grant approval.
use super::{Fetch, FileOperand, PreparedCommand, ReplayIdentity, ResolvedOperand};
use std::{
    collections::HashMap,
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
    pub unlocated: Vec<String>,
    pub requests: Vec<Fetch>,
    pub registry_ping: bool,
    pub node_version: bool,
    pub uname: bool,
    pub root_pwd: bool,
}

fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    (name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
        && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    .then_some((name, value))
}

// Separate operators before shlex removes quoting. Keep quoted URL queries
// intact. NUL cannot appear in argv, so use it to mark expandable dollars
// while keeping escaped and single-quoted dollars literal.
fn shell_commands<'a>(
    arg: &'a str,
    positional: &'a [String],
) -> impl Iterator<Item = Vec<String>> + 'a {
    let mut chars = arg.chars().peekable();
    let mut values = HashMap::new();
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
                '>' | '<' if quote.is_none() => command.push(' '),
                '$' if quote != Some('\'') => command.push('\0'),
                _ => command.push(c),
            }
        }
        let mut words = Vec::new();
        let mut assigning = true;
        for mut word in shlex::split(&command).unwrap_or_default() {
            if matches!(word.as_str(), "\0@" | "\0{@}" | "\0*" | "\0{*}") {
                // Conservatively retain each forwarded operand, including
                // when the shell may join them into a single word.
                for value in positional.iter().skip(1) {
                    let Some(remaining) = budget.checked_sub(value.len() + 1) else {
                        break;
                    };
                    budget = remaining;
                    words.push(value.clone());
                }
                assigning = false;
                continue;
            }
            if word.contains('\0') {
                if let Some(expanded) = substitute(&word, &values, positional, &mut budget) {
                    word = expanded;
                }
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
        Some(words)
    })
}

// Only substitute literal assignments and arguments supplied after -c's
// command string, starting with the shell's $0.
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
            "/usr/bin/wc" => b"clmw",
            "/usr/bin/head" | "/usr/bin/tail" => {
                if matches!(args, [flag, n, ..] if matches!(flag.as_str(), "-n" | "-c") && n.parse::<usize>().is_ok())
                {
                    return Some(&args[2..]);
                }
                b"qv"
            }
            "/usr/bin/grep" => b"EFGHiIlnosvwx",
            "/usr/bin/cmp" => b"lsx",
            "/bin/ls" => b"1alAFhd",
            _ => return None,
        };
        let n = FileOperand::short_options(args, &['-'], flags);
        let terminated = args.get(n).is_some_and(|s| s == "--");
        let mut files = &args[n + usize::from(terminated)..];
        if !terminated && files.iter().any(|s| s.starts_with('-')) {
            return None;
        }
        if self.executable == Path::new("/usr/bin/grep") {
            files = files.get(1..)?;
        }
        Some(files)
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
        if self.executable == Path::new("/bin/rm") {
            let n = FileOperand::short_options(args, &['-'], b"fi");
            let terminated = args.get(n).is_some_and(|s| s == "--");
            let paths = &args[n + usize::from(terminated)..];
            if terminated || paths.iter().all(|s| !s.starts_with('-')) {
                return (Effect::Delete, paths);
            }
        }
        (Effect::Opaque, args)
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
            effects.record_words(script, Some(positional), &resolve, &mut wrapped_npm);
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
    // Explicit ls operands are collected with the other files. For implicit
    // listings snapshot the current directory, keeping pwd distinct from ls.
    fn record_directory_inspection(
        &mut self,
        mut words: &[String],
        directory: Option<&Path>,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) {
        let Some(directory) = directory else { return };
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
        let Some((program, args)) = words.split_first() else {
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
        positional: Option<&[String]>,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
        npm: &mut bool,
    ) {
        let mut directory = Some(PathBuf::new());
        for (i, words) in shell_commands(arg, positional.unwrap_or_default()).enumerate() {
            if i > 0 {
                *npm = false;
            }
            if words.first().is_some_and(|word| word == "cd") {
                directory = change_directory(directory.as_deref(), &words[1..]);
                continue;
            }
            if positional.is_some() {
                self.record_directory_inspection(&words, directory.as_deref(), resolve);
            }
            let mut node = false;
            for word in words {
                let word = word.replace('\0', "$");
                if self.record_url(&word) {
                    continue;
                }
                if *npm && word == "ping" {
                    self.registry_ping = true;
                } else if node && version_flag(&word) {
                    self.node_version = true;
                } else if !word.starts_with('-') && !word.contains("://") {
                    let file = assignment(&word).map_or(word.as_str(), |(_, value)| value);
                    match join_path(directory.as_deref(), file) {
                        Some(path) if path != Path::new(arg) => {
                            self.record_file(path.to_str().unwrap(), resolve);
                        }
                        None => {
                            if let Some(name) = Path::new(file).file_name() {
                                self.unlocated.push(name.to_string_lossy().into_owned());
                            }
                        }
                        _ => {}
                    }
                }
                // Options and their values may separate npm from its subcommand,
                // in a shell string or across a wrapper's separate arguments.
                *npm |= Path::new(&word).ends_with("npm");
                self.uname |= Path::new(&word).ends_with("uname");
                node = Path::new(&word).ends_with("node");
            }
        }
    }
}

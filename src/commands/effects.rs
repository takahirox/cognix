//! Task-local refusal comparisons. These classifications never grant approval.
use super::{Fetch, FileOperand, PreparedCommand, ResolvedOperand};
use std::path::Path;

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
    pub requests: Vec<Fetch>,
    pub registry_ping: bool,
    pub node_version: bool,
    pub uname: bool,
}

fn assignment_value(word: &str) -> Option<&str> {
    let (name, value) = word.split_once('=')?;
    (name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
        && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    .then_some(value)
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
        program: usize,
        resolve: impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> CommandEffects {
        let (kind, paths) = self.file_effects();
        let mut effects = CommandEffects {
            kind,
            ..Default::default()
        };
        let argv = &self.argv[program..];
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
        let mut wrapped_npm = false;
        for path in paths {
            if kind == Effect::Opaque {
                if effects.record_url(path) || ping {
                    continue;
                }
                effects.record_words(path, &resolve, &mut wrapped_npm);
            }
            effects.record_file(path, &resolve);
        }
        effects
    }
}

impl CommandEffects {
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
            .or_else(|| assignment_value(word))
            .unwrap_or(word);
        if let Ok(url) = Fetch::parse(value) {
            self.requests.push(url);
            return true;
        }
        false
    }

    // Extract literal words for refusal matching only. Never evaluate shell
    // code, expand variables or change the submitted argv.
    fn record_words(
        &mut self,
        arg: &str,
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
        npm: &mut bool,
    ) {
        let mut node = false;
        for word in shlex::split(arg).unwrap_or_default() {
            // Preserve complete quoted URLs as well as words next to shell
            // separators, which shlex leaves attached.
            self.record_url(&word);
            for (index, part) in word.split([';', '>', '<', '|']).enumerate() {
                if index > 0 {
                    *npm = false;
                }
                if part != word && self.record_url(part) {
                    continue;
                }
                if let Some(value) = assignment_value(part) {
                    if !value.contains("://") {
                        self.record_file(value, resolve);
                    }
                }
                if *npm && part == "ping" {
                    self.registry_ping = true;
                } else if node && version_flag(part) {
                    self.node_version = true;
                } else if part != arg && !part.starts_with('-') && !part.contains("://") {
                    self.record_file(part, resolve);
                }
                // Options and their values may separate npm from its subcommand,
                // in a shell string or across a wrapper's separate arguments.
                *npm |= Path::new(part).ends_with("npm");
                self.uname |= Path::new(part).ends_with("uname");
                node = Path::new(part).ends_with("node");
            }
        }
    }
}

//! Auto approval for bounded operations, independent of the launch boundary.
use super::{ExecutionPolicy, PreparedCommand, SandboxMode};
use std::io::ErrorKind;

#[derive(Clone, Copy)]
enum Target {
    File,
    Directory,
    CreateDirectory,
    NewObject,
}

impl PreparedCommand {
    // Require plain project operands. In particular, never treat a flag,
    // response file, hidden path, symlink or special file as ordinary input.
    fn ordinary_path(&self, path: &str, target: Target) -> bool {
        let mut current = self.root.clone();
        let mut parts = path
            .strip_prefix("./")
            .unwrap_or(path)
            .split('/')
            .peekable();
        while let Some(part) = parts.next() {
            if !part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return false;
            }
            current.push(part);
            let last = parts.peek().is_none();
            match current.symlink_metadata() {
                Ok(meta) if last => {
                    return match target {
                        Target::File => meta.is_file(),
                        Target::Directory | Target::CreateDirectory => meta.is_dir(),
                        Target::NewObject => false,
                    };
                }
                Ok(meta) if meta.is_dir() => (),
                Err(e)
                    if e.kind() == ErrorKind::NotFound
                        && (matches!(target, Target::CreateDirectory)
                            || last && matches!(target, Target::NewObject)) => {}
                _ => return false,
            }
        }
        true
    }

    pub(crate) fn creates_paths(&self) -> bool {
        self.executable.to_str() == Some("/bin/mkdir")
            || self.executable.to_str() == Some("/usr/bin/clang")
                && self.argv.get(1).is_some_and(|s| s == "-c")
    }

    // Return only the effective project operands. Unknown effects never
    // qualify, even if the command happens to have an exact allowlist entry.
    pub(crate) fn routine(&self) -> Option<&[String]> {
        let ExecutionPolicy::Sandbox(mode) = self.policy else {
            return None;
        };
        if self.broker
            || self.fetch.is_some()
            || self.loopback.is_some()
            || self.local_dev.is_some()
            || self.invocation != self.executable
            || !(self.executable.file_name() == Some(self.argv[0].as_ref())
                || self.executable.to_str() == Some(&self.argv[0]))
        {
            return None;
        }
        let args = &self.argv[1..];
        let file = |s: &String| self.ordinary_path(s, Target::File);
        let workspace = mode == SandboxMode::WorkspaceWrite;
        match self.executable.to_str()? {
            "/bin/ls" => {
                let flags = super::FileOperand::short_options(args, &['-'], b"1alAFh");
                match &args[flags..] {
                    [] => Some(&[]),
                    [path] if path == "." => Some(&[]),
                    [path] if self.ordinary_path(path, Target::Directory) => Some(&args[flags..]),
                    _ => None,
                }
            }
            "/bin/cat" => match args {
                [path] if file(path) => Some(args),
                [end, path] if end == "--" && file(path) => Some(&args[1..]),
                _ => None,
            },
            "/usr/bin/grep" => {
                let mut rest = args;
                for flag in ["-n", "--"] {
                    if rest.first().is_some_and(|s| s == flag) {
                        rest = &rest[1..];
                    }
                }
                match rest {
                    [pattern, path] if !pattern.starts_with('-') && file(path) => Some(&rest[1..]),
                    _ => None,
                }
            }
            "/bin/mkdir" if workspace => match args {
                [flag, paths @ ..]
                    if flag == "-p"
                        && !paths.is_empty()
                        && paths
                            .iter()
                            .all(|s| self.ordinary_path(s, Target::CreateDirectory)) =>
                {
                    Some(paths)
                }
                _ => None,
            },
            // No compiler options from the project, linker, build scripts or
            // existing output. Use the standalone Apple toolchain only.
            "/usr/bin/clang" if workspace && self.developer_dir.is_some() => match args {
                [check, source]
                    if check == "-fsyntax-only" && source.ends_with(".c") && file(source) =>
                {
                    Some(&args[1..])
                }
                [compile, source, out, object]
                    if compile == "-c"
                        && out == "-o"
                        && source.ends_with(".c")
                        && file(source)
                        && object.ends_with(".o")
                        && self.ordinary_path(object, Target::NewObject) =>
                {
                    Some(&args[1..])
                }
                _ => None,
            },
            "/usr/bin/cmp" if matches!(args, [a, b] if file(a) && file(b)) => Some(args),
            "/bin/test" if matches!(args, [flag, path] if matches!(flag.as_str(), "-s" | "-f") && file(path)) => {
                Some(&args[1..])
            }
            _ => None,
        }
    }

    // Other commands can execute arbitrary code, including a refused
    // operation hidden behind a script or wrapper with entirely new argv.
    pub(crate) fn bounded_targets(&self) -> Option<&[String]> {
        if self.fetch.is_some()
            || self.low_risk()
            || !self.broker
                && self.loopback.is_none()
                && self.local_dev.is_none()
                && matches!(
                    self.executable.to_str(),
                    Some("/bin/echo" | "/usr/bin/true" | "/usr/bin/false")
                )
        {
            Some(&[])
        } else {
            self.routine()
        }
    }
}

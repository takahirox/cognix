//! Cognix arguments and persisted settings.
use crate::{
    action::{ApprovalMode, SandboxMode},
    network::deny_origin,
    provider::{DEFAULT_OLLAMA_URL, normalize_ollama_url, validate_model},
    runtime::DownloadLimits,
};
use clap::{CommandFactory, FromArgMatches, Parser, error::ErrorKind, parser::ValueSource};
use serde::Deserialize;
use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

fn parse_number(s: &str) -> Result<usize, String> {
    s.parse().map_err(|_| "must be a positive integer".into())
}
fn positive(n: usize) -> Result<usize, String> {
    (n > 0)
        .then_some(n)
        .ok_or("must be greater than zero".into())
}
fn seconds(n: usize) -> Result<usize, String> {
    positive(n)?;
    (n <= 86400)
        .then_some(n)
        .ok_or("must be at most 86400 seconds".into())
}
fn context(n: usize) -> Result<usize, String> {
    (n >= 8192)
        .then_some(n)
        .ok_or("must be at least 8192".into())
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    model: Option<String>,
    brave_api_key: Option<String>,
    exa_api_key: Option<String>,
    review_model: Option<String>,
    approval_mode: Option<ApprovalMode>,
    sandbox_mode: Option<SandboxMode>,
    #[serde(default)]
    allow_local_dev: bool,
    deny_network: Option<Vec<String>>,
    #[serde(default)]
    download: DownloadLimits,
    ollama_url: Option<String>,
    max_steps: Option<usize>,
    num_ctx: Option<usize>,
    num_predict: Option<usize>,
    model_timeout: Option<usize>,
    command_timeout: Option<usize>,
    output_limit: Option<usize>,
}

pub(crate) fn config_path() -> Option<PathBuf> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".cognix/config.toml"))
}

impl Config {
    fn load(root: &std::path::Path) -> Result<Self, clap::Error> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        let error = |detail: &str| {
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!(
                    "Configuration {}: {detail}",
                    crate::terminal::text(&path.to_string_lossy())
                ),
            )
        };
        // A FIFO must open without waiting for a writer so we can check its type.
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(error(&e.to_string())),
        };
        if !file
            .metadata()
            .map_err(|e| error(&e.to_string()))?
            .is_file()
        {
            return Err(error("expected a regular file"));
        }
        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .map_err(|e| error(&e.to_string()))?;
        let mut config: Self = toml::from_str(&contents).map_err(|e| {
            // Both the source excerpt and the parser message can contain secrets,
            // even when the setting name is misspelled. Only emit static details.
            let offset = e.span().map_or(0, |span| span.start);
            let line = contents
                .bytes()
                .take(offset)
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            let detail = if e.message().starts_with("unknown field") {
                "unknown field"
            } else if e.message().starts_with("download limit overflows bytes") {
                "download limit is too large to represent in bytes"
            } else if e.message().starts_with("invalid type") {
                "invalid type"
            } else if e.message().starts_with("unknown variant") {
                match contents
                    .lines()
                    .nth(line - 1)
                    .and_then(|s| s.split_once('='))
                {
                    Some((name, _)) if name.trim() == "approval_mode" => "invalid approval_mode",
                    Some((name, _)) if name.trim() == "sandbox_mode" => "invalid sandbox_mode",
                    _ => "invalid option",
                }
            } else {
                "check syntax and setting values"
            };
            error(&format!("TOML parse error near line {line}: {detail}"))
        })?;
        if [&config.brave_api_key, &config.exa_api_key]
            .into_iter()
            .flatten()
            .any(|key| !key.is_empty())
        {
            // Project reads (including patch previews) must never expose the settings file.
            let file = path.canonicalize().map_err(|e| error(&e.to_string()))?;
            let root = root.canonicalize().map_err(|e| error(&e.to_string()))?;
            if file.starts_with(root) {
                return Err(error(
                    "Store search API keys outside the project. Select a narrower --root or remove saved keys and use environment overrides",
                ));
            }
        }
        if let Some(model) = &config.model {
            validate_model(model).map_err(|e| error(&format!("model: {e}")))?;
        }
        if let Some(model) = &config.review_model {
            validate_model(model).map_err(|e| error(&format!("review_model: {e}")))?;
        }
        if let Some(origins) = &mut config.deny_network {
            for origin in origins {
                *origin = deny_origin(origin).map_err(|e| error(&format!("deny_network: {e}")))?;
            }
        }
        if let Some(url) = &config.ollama_url {
            normalize_ollama_url(url).map_err(|e| error(&format!("ollama_url: {e}")))?;
        }
        for (key, value, validate) in [
            ("max_steps", config.max_steps, positive as fn(usize) -> _),
            ("num_ctx", config.num_ctx, context),
            ("num_predict", config.num_predict, positive),
            ("model_timeout", config.model_timeout, seconds),
            ("command_timeout", config.command_timeout, seconds),
            ("output_limit", config.output_limit, positive),
        ] {
            if let Some(value) = value {
                validate(value).map_err(|e| error(&format!("{key} {e}")))?;
            }
        }
        Ok(config)
    }
}

#[derive(Parser)]
#[command(
    version,
    about = "Cognix: local edit-and-verify agent. Ctrl-C cancels; /exit quits."
)]
pub struct Args {
    #[arg(long, default_value = ".")]
    pub root: PathBuf,
    #[arg(long, env = "COGNIX_MODEL", default_value = "qwen3-coder:30b")]
    pub model: String,
    /// Local reviewer model in auto mode. Defaults to the effective working model.
    #[arg(long, value_parser = |s: &str| validate_model(s).map(|()| s.to_owned()))]
    pub review_model: Option<String>,
    /// Include the complete escaped patch plan after the bounded approval preview.
    #[arg(long)]
    pub full_patch_plan: bool,
    /// Approval mechanism selected for this session.
    #[arg(long, value_enum, default_value = "manual")]
    pub approval_mode: ApprovalMode,
    /// Filesystem isolation used in manual and auto modes.
    #[arg(long, value_enum, default_value = "workspace-write")]
    pub sandbox_mode: SandboxMode,
    #[arg(skip)]
    pub deny_network: Vec<String>,
    #[arg(skip)]
    pub download: DownloadLimits,
    #[arg(skip)]
    pub brave_api_key: Option<String>,
    #[arg(skip)]
    pub overridden_brave_api_key: Option<String>,
    #[arg(skip)]
    pub exa_api_key: Option<String>,
    #[arg(skip)]
    pub overridden_exa_api_key: Option<String>,
    #[arg(long, env = "COGNIX_OLLAMA_URL", default_value = DEFAULT_OLLAMA_URL)]
    pub ollama_url: String,
    #[arg(long, hide = true, alias = "dev-provision-model")]
    pub dev_launcher: bool,
    #[arg(long)]
    pub task: Option<String>,
    /// Restrict command proposals to these exact argv arrays in manual or auto mode.
    #[arg(long, value_name = "JSON_ARGV")]
    pub allow_command: Vec<String>,
    /// Review a workspace TCP relay for one exact argv, address 127.0.0.1, port and operation (listen/connect/both).
    #[arg(long, value_name = "JSON")]
    pub allow_loopback: Option<crate::commands::LoopbackPolicy>,
    /// Allow any workspace program to listen on TCP, access existing local services via raw TCP and use Unix sockets in the project and private scratch directory. Wildcard listeners may be reachable from the LAN. In auto mode this session grant needs no per-command review. Public destinations still need approval. Optional JSON restricts access to one reviewed command and TCP port.
    #[arg(long, num_args = 0..=1, default_missing_value = "session", value_name = "JSON", conflicts_with = "allow_loopback")]
    pub allow_local_dev: Option<crate::commands::LocalDevPolicy>,
    /// Cap working model requests per task (positive integer). No cap by default.
    #[arg(long, value_parser = |s: &str| parse_number(s).and_then(positive))]
    pub max_steps: Option<usize>,
    #[arg(long, default_value = "16384", value_parser = |s: &str| parse_number(s).and_then(context))]
    pub num_ctx: usize,
    /// Cap each working response, including retries. By default, use all context left after the estimated prompt.
    #[arg(long, value_parser = |s: &str| parse_number(s).and_then(positive))]
    pub num_predict: Option<usize>,
    /// Seconds a working request can go without stream data or a successful Ollama /api/version check. Retry idle or disconnected streams up to twice. Automatic review uses one total deadline.
    #[arg(long, default_value = "120", value_parser = |s: &str| parse_number(s).and_then(seconds))]
    pub model_timeout: usize,
    /// Seconds for launch checks and foreground operations. Ordinary commands keep running during destination approval and between waits.
    #[arg(long, default_value = "30", value_parser = |s: &str| parse_number(s).and_then(seconds))]
    pub command_timeout: usize,
    /// Bytes per response for combined command output, documentation text or search results. Long ordinary output keeps both ends.
    #[arg(long, default_value = "16384", value_parser = |s: &str| parse_number(s).and_then(positive))]
    pub output_limit: usize,
}

impl Args {
    pub fn try_parse_configured(
        args: impl IntoIterator<Item = OsString>,
    ) -> Result<Self, clap::Error> {
        // Parse first so --help and --version work even with a broken config.
        let matches = Self::command().try_get_matches_from(args)?;
        let mut args = Self::from_arg_matches(&matches)?;
        let config = Config::load(&args.root)?;
        args.brave_api_key = config.brave_api_key;
        // A full-access command can still read the saved key, even when
        // an empty override disables that provider for this session.
        if let Some(key) = std::env::var_os("BRAVE_SEARCH_API_KEY") {
            args.overridden_brave_api_key = args
                .brave_api_key
                .replace(key.to_string_lossy().into_owned());
        }
        args.exa_api_key = config.exa_api_key;
        if let Some(key) = std::env::var_os("EXA_API_KEY") {
            args.overridden_exa_api_key =
                args.exa_api_key.replace(key.to_string_lossy().into_owned());
        }
        let use_config = |key| matches.value_source(key) == Some(ValueSource::DefaultValue);
        if use_config("model") {
            args.model = config.model.unwrap_or(args.model);
        }
        args.review_model = args.review_model.or(config.review_model);
        if use_config("approval_mode") {
            args.approval_mode = config.approval_mode.unwrap_or(args.approval_mode);
        }
        if use_config("sandbox_mode") {
            args.sandbox_mode = config.sandbox_mode.unwrap_or(args.sandbox_mode);
        }
        if config.allow_local_dev && args.allow_local_dev.is_none() {
            if args.allow_loopback.is_some() {
                return Err(clap::Error::raw(
                    ErrorKind::ArgumentConflict,
                    "allow_local_dev = true conflicts with --allow-loopback",
                ));
            }
            args.allow_local_dev = Some(crate::commands::LocalDevPolicy::session());
        }
        if (args.allow_loopback.is_some() || args.allow_local_dev.is_some())
            && (args.approval_mode == ApprovalMode::FullAccess
                || args.sandbox_mode != SandboxMode::WorkspaceWrite)
        {
            return Err(clap::Error::raw(
                ErrorKind::ArgumentConflict,
                "--allow-loopback or --allow-local-dev requires workspace-write with manual or auto approval",
            ));
        }
        // Fixed network rules can name a tool relative to --root.
        if let Some(program) = args
            .allow_loopback
            .as_ref()
            .map(|rule| rule.program())
            .or_else(|| {
                args.allow_local_dev
                    .as_ref()
                    .and_then(|rule| rule.program())
            })
        {
            crate::commands::resolve_executable(&args.root, program)
                .map_err(|e| clap::Error::raw(ErrorKind::ValueValidation, e))?;
        }
        args.download = config.download;
        args.deny_network = config.deny_network.unwrap_or_default();
        if use_config("ollama_url") {
            args.ollama_url = config.ollama_url.unwrap_or(args.ollama_url);
        }
        args.max_steps = args.max_steps.or(config.max_steps);
        if use_config("num_ctx") {
            args.num_ctx = config.num_ctx.unwrap_or(args.num_ctx);
        }
        args.num_predict = args.num_predict.or(config.num_predict);
        if args.num_predict.is_some_and(|n| n >= args.num_ctx) {
            return Err(clap::Error::raw(
                ErrorKind::ValueValidation,
                "num_predict (--num-predict) must be smaller than num_ctx (--num-ctx)",
            ));
        }
        if use_config("model_timeout") {
            args.model_timeout = config.model_timeout.unwrap_or(args.model_timeout);
        }
        if use_config("command_timeout") {
            args.command_timeout = config.command_timeout.unwrap_or(args.command_timeout);
        }
        if use_config("output_limit") {
            args.output_limit = config.output_limit.unwrap_or(args.output_limit);
        }
        Ok(args)
    }

    pub fn reviewer_model(&self) -> &str {
        self.review_model.as_deref().unwrap_or(&self.model)
    }
}

#[cfg(test)]
#[test]
fn download_defaults_and_checked_decimal_gb() {
    use serde_json::json;
    for (settings, maximum, reserve) in [
        ("", None, 10_000_000_000_u64),
        ("[download]\nmax_size_gb = 0", None, 10_000_000_000),
        ("download = { min_free_disk_gb = 1 }", None, 1_000_000_000),
        (
            "[download]\nmax_size_gb = 2\nmin_free_disk_gb = 0",
            Some(2_000_000_000_u64),
            0,
        ),
    ] {
        let limits = toml::from_str::<Config>(settings).unwrap().download;
        assert_eq!(
            json!(limits),
            json!({"max_size_bytes":maximum,"min_free_disk_bytes":reserve})
        );
    }
    for bad in [
        "download = []",
        "download = [0, 0]",
        "[[download]]\nmax_size_gb = 1",
    ] {
        assert!(toml::from_str::<Config>(bad).is_err(), "{bad}");
    }
    for bad in [
        "max_size_gb = -1",
        "min_free_disk_gb = 0.5",
        "max_size_gb = 18446744074",
        "min_free_disk_gb = 18446744074",
        "max_size_mb = 1",
    ] {
        assert!(
            toml::from_str::<Config>(&format!("[download]\n{bad}")).is_err(),
            "{bad}"
        );
    }
}

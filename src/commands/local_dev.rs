//! A host-selected direct TCP exception for one workspace command.
use crate::{network::Fetch, schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{num::NonZeroU16, time::Duration};

#[derive(Clone, Serialize)]
pub struct LocalDevPolicy {
    argv: Vec<String>,
    port: NonZeroU16,
    #[serde(flatten)]
    mode: Mode,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum Mode {
    Serve { path: String, expect: String },
    Test {},
}

impl std::str::FromStr for LocalDevPolicy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Rule {
            argv: Value,
            port: NonZeroU16,
            #[serde(flatten)]
            mode: Mode,
        }
        let rule: Rule = serde_json::from_str(text)
            .map_err(|e| format!("Invalid local development policy: {e}"))?;
        let argv = schema::argv(&rule.argv)?;
        super::resolve_executable(&argv[0])?;
        if Fetch::from_argv(&argv)?.is_some() {
            return Err("A brokered GET cannot use direct TCP".into());
        }
        if let Mode::Serve { path, expect } = &rule.mode {
            if !path.starts_with('/')
                || path.starts_with("//")
                || path.len() > 2048
                || !path
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
                || path.parse::<hyper::Uri>().is_err()
            {
                return Err("Expected an HTTP path beginning with / (up to 2048 bytes)".into());
            }
            if expect.is_empty() || expect.len() > 1024 {
                return Err("Expected body text must be 1–1024 bytes".into());
            }
        }
        Ok(Self {
            argv,
            port: rule.port,
            mode: rule.mode,
        })
    }
}

impl LocalDevPolicy {
    pub(crate) fn matches(&self, argv: &[String]) -> bool {
        self.argv == argv
    }

    pub(crate) fn probe(&self) -> Result<Option<Fetch>, String> {
        match &self.mode {
            Mode::Serve { path, .. } => {
                Fetch::parse(&format!("http://127.0.0.1:{}{path}", self.port)).map(Some)
            }
            Mode::Test {} => Ok(None),
        }
    }

    pub(crate) fn check(
        &self,
        denied: &[String],
        ollama_port: u16,
        mut refused_ports: impl Iterator<Item = u16>,
    ) -> Result<(), String> {
        let port = self.port.get();
        if port == 11434 || port == ollama_port {
            return Err("Direct TCP on the Ollama port is prohibited".into());
        }
        // A raw client can replay any refused request on this port. Serve
        // mode instead checks the one exact GET performed by the host.
        if matches!(self.mode, Mode::Test {}) && refused_ports.any(|p| p == port) {
            return Err(format!(
                "Direct TCP port {port} conflicts with a previously refused request in this session"
            ));
        }
        // Seatbelt cannot distinguish host aliases or HTTP from HTTPS.
        for origin in denied {
            let url = reqwest::Url::parse(origin).map_err(|_| "Invalid denied origin")?;
            if url.port_or_known_default() == Some(port) {
                return Err(format!(
                    "Direct TCP port {port} conflicts with an explicitly denied origin"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn scope(&self, timeout: Duration) -> Value {
        json!({
            "protocol":"tcp", "transport":"direct", "rule":self,
            "duration":"this command and descendants only", "timeout_ms":timeout.as_millis(),
            "listener":"One listener each on 127.0.0.1 and ::1 on the selected port. All other local programs can connect. Cognix supplies loopback-bound TCP sockets through Python and Node startup hooks. The sandbox denies direct binds.",
            "client": match self.mode {
                Mode::Serve { .. } => "No outbound command connections over TCP. Cognix checks HTTP 200 and body text on 127.0.0.1, then stops the server.",
                Mode::Test {} => "Raw TCP to this Mac on the selected port, including other local services that acquire that port. No HTTP filtering."
            }
        })
    }
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::Session;

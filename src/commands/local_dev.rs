//! Host authorization for local TCP. A command can request verification,
//! but cannot grant itself access or widen an existing fixed rule.
use crate::{network::Fetch, schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, num::NonZeroU16, time::Duration};

#[derive(Clone, Serialize)]
pub struct LocalDevPolicy {
    #[serde(flatten)]
    fixed: Option<Fixed>,
    #[serde(flatten)]
    mode: Mode,
    #[serde(skip)]
    pub(super) excluded: BTreeSet<u16>,
}

#[derive(Clone, Serialize)]
struct Fixed {
    argv: Vec<String>,
    port: NonZeroU16,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum Mode {
    Serve(HttpCheck),
    Test {},
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpCheck {
    path: String,
    expect: String,
}

impl HttpCheck {
    fn validate(&self) -> Result<(), String> {
        let path = &self.path;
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
        if self.expect.is_empty() || self.expect.len() > 1024 {
            return Err("Expected body text must be 1–1024 bytes".into());
        }
        Ok(())
    }

    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        let check: Self = serde_json::from_value(value.clone())
            .map_err(|e| format!("Invalid local_http check: {e}"))?;
        check.validate()?;
        Ok(check)
    }
}

impl std::str::FromStr for LocalDevPolicy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if text == "session" {
            return Ok(Self::session());
        }
        // Never silently expand a previously port-scoped CLI grant.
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
        if Fetch::from_argv(&argv)?.is_some() {
            return Err("A brokered GET cannot use direct TCP".into());
        }
        if let Mode::Serve(check) = &rule.mode {
            check.validate()?;
        }
        Ok(Self {
            fixed: Some(Fixed {
                argv,
                port: rule.port,
            }),
            mode: rule.mode,
            excluded: BTreeSet::new(),
        })
    }
}

impl LocalDevPolicy {
    pub(crate) fn session() -> Self {
        Self {
            fixed: None,
            mode: Mode::Test {},
            excluded: BTreeSet::new(),
        }
    }

    pub fn is_session(&self) -> bool {
        self.fixed.is_none()
    }

    pub(super) fn port(&self) -> Option<u16> {
        self.fixed.as_ref().map(|f| f.port.get())
    }

    pub(crate) fn program(&self) -> Option<&str> {
        self.fixed.as_ref().map(|rule| rule.argv[0].as_str())
    }

    pub(crate) fn matches(&self, argv: &[String]) -> bool {
        self.fixed.as_ref().is_none_or(|f| f.argv == argv)
    }

    pub(crate) fn probe(&self) -> Result<Option<Fetch>, String> {
        match (&self.mode, self.port()) {
            (Mode::Serve(check), Some(port)) => {
                Fetch::parse(&format!("http://127.0.0.1:{port}{}", check.path)).map(Some)
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn prepare(
        &self,
        check: Option<&Value>,
        denied: &[String],
        ollama_port: u16,
        refused_ports: impl Iterator<Item = u16>,
    ) -> Result<Self, String> {
        let mut rule = self.clone();
        if let Some(value) = check {
            if !self.is_session() {
                return Err("local_http cannot override a fixed --allow-local-dev rule".into());
            }
            rule.mode = Mode::Serve(HttpCheck::parse(value)?);
        }
        rule.excluded.extend([11434, ollama_port]);
        if self.port().is_some_and(|p| rule.excluded.contains(&p)) {
            return Err("Direct TCP on the Ollama port is prohibited".into());
        }
        // A raw client can replay any refused request on a port. A fixed
        // serve-only grant instead checks the exact GET performed by the host.
        if self.is_session() || matches!(self.mode, Mode::Test {}) {
            rule.excluded.extend(refused_ports);
            if let Some(port) = self.port().filter(|p| rule.excluded.contains(p)) {
                return Err(format!(
                    "Direct TCP port {port} conflicts with a previously refused request in this session"
                ));
            }
        }
        // Seatbelt cannot distinguish host aliases or HTTP from HTTPS.
        for origin in denied {
            let url = reqwest::Url::parse(origin).map_err(|_| "Invalid denied origin")?;
            let port = url.port_or_known_default().ok_or("Invalid denied port")?;
            if self.port() == Some(port) {
                return Err(format!(
                    "Direct TCP port {port} conflicts with an explicitly denied origin"
                ));
            }
            rule.excluded.insert(port);
        }
        Ok(rule)
    }

    pub(super) fn serving(&self) -> bool {
        matches!(self.mode, Mode::Serve(_))
    }

    pub(super) fn scope(&self, timeout: Duration) -> Value {
        let mut scope = json!({
            "protocol":"tcp", "transport":"direct", "rule":self,
            "duration":"this command and descendants only", "timeout_ms":self.serving().then_some(timeout.as_millis()),
            "listener": if self.is_session() {
                "Any program can listen on TCP. Other local programs can connect. A wildcard bind may make the server reachable from the LAN while the command runs."
            } else {
                "This fixed rule supplies Python and Node listeners on 127.0.0.1 and ::1 on the selected port. All other local programs can connect. Native TCP binds are denied."
            },
            "client": if self.is_session() {
                "Raw TCP to existing local services on this Mac on any non-excluded port. No HTTP filtering."
            } else if matches!(self.mode, Mode::Serve(_)) {
                "No direct local client access."
            } else {
                "Raw TCP to this Mac on the selected port, including other local services that acquire that port. No HTTP filtering."
            }
        });
        if self.is_session() {
            scope["unix_sockets"] = json!(
                "Listen and connect in the project and the session's private scratch directory, excluding the project root's .git."
            );
            scope["ports"] =
                json!("OS-assigned or fixed, including concurrent listeners and restarts");
            scope["excluded_ports"] = json!(self.excluded);
        }
        if matches!(self.mode, Mode::Serve(_)) {
            scope["verification"] = json!(
                "Check HTTP 200 and body text on the first listener found over loopback, then stop the job."
            );
        }
        scope
    }
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::Session;

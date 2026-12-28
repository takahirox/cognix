//! The runtime prepares one review at a time per command. The proxy can
//! finish automatic reviews between waits, sharing session policy with the runtime.
use super::*;
use commands::proxy::{self, Destination, Event, Policy, Session, Transport};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, mpsc};

#[derive(Default)]
struct Decisions {
    session: HashSet<Destination>,
    denied: HashSet<Destination>,
    // Tunnels also honor explicit origin restrictions and refused GETs.
    blocked: HashSet<Destination>,
}

#[derive(Default)]
pub(super) struct Permissions {
    decisions: Arc<Mutex<Decisions>>,
    addresses: proxy::KnownAddresses,
    #[cfg(test)]
    pub(super) lookups: Arc<Mutex<Vec<Destination>>>,
    #[cfg(test)]
    pub(super) fixtures: HashMap<Destination, std::net::SocketAddr>,
    #[cfg(test)]
    pub(super) listener: Option<std::sync::Weak<tokio::net::TcpListener>>,
}

impl Permissions {
    pub(super) fn describe_session(&self, plan: &mut ActionPlan) {
        let access = "Public TCP requires destination approval. TLS clients can use the macOS certificate validation service.";
        plan.preview.push_str(&format!("\n{access}"));
        plan.evidence["proxy"] = json!(access);
        let decisions = self.decisions.lock().unwrap();
        if !decisions.session.is_empty() {
            let grants: BTreeSet<_> = decisions
                .session
                .iter()
                .filter(|dest| !decisions.blocked.contains(dest))
                .map(|dest| format!("{}:{}", dest.host, dest.port))
                .collect();
            if !grants.is_empty() {
                plan.preview.push_str(&format!(
                    "\nSession TCP grants, subject to current denials: {}",
                    json!(grants)
                ));
                plan.evidence["session_tcp_grants"] = json!(grants);
            }
        }
    }

    pub(super) fn denied(&self, fetch: &Fetch) -> bool {
        Destination::from_url(fetch.url())
            .is_some_and(|dest| self.decisions.lock().unwrap().denied.contains(&dest))
    }
}

// A different fixed relay is independent only when the refusal was for
// the original relay. Changing an unused relay cannot clear a proxy refusal.
pub(super) fn changed_refused_relay(previous: &Value, args: &Value, events: &[Value]) -> bool {
    let relay = |args: &Value| Destination::parse(args["tcp_relay"].as_str()?, None).ok();
    let (Some(old), Some(new)) = (relay(previous), relay(args)) else {
        return false;
    };
    let mut refusals = events.iter().filter(|event| was_refused(event)).peekable();
    old != new
        && refusals.peek().is_some()
        && refusals.all(|event| {
            event["scope"]["transport"] == "tcp_relay"
                && event["scope"]["host"] == old.host
                && event["scope"]["port"] == old.port
        })
}

pub(super) struct Proxy {
    runtime: tokio::runtime::Handle,
    lifetime: Cancellation,
    events: mpsc::Receiver<Event>,
    connections: Arc<Mutex<Connections>>,
    session: bool,
}

enum Grant {
    Command,
    SessionApproved,
    SessionReused,
}

// Only new destinations go through the runtime's review queue. Never hold
// this lock during a prompt, DNS lookup or upstream connection.
#[derive(Default)]
pub(crate) struct Connections {
    grants: HashMap<Destination, Grant>,
    decisions: Arc<Mutex<Decisions>>,
    command_cancel: Cancellation,
    task_limit: Option<Arc<ReviewLimit>>,
    confirmation: Option<(Review, Confirmation, Value)>,
    review_limit: Option<String>,
    pub(crate) pending: HashMap<Destination, broadcast::Sender<proxy::Decision>>,
    reviewing: Option<(Destination, Transport)>,
    report: Vec<Value>,
    report_truncated: bool,
}

struct Review {
    session: bool,
    dest: Destination,
    plan: ActionPlan,
}

fn duration(session: bool) -> &'static str {
    if session {
        SESSION
    } else {
        "this command and children only"
    }
}

const SESSION: &str =
    "all sandboxed proxy commands and children, including local development, for this session";
const ACCESS: &str = "Public TCP including HTTP and CONNECT, multiple requests and uploads, no path or TLS inspection";
pub(super) const MAX_REPORT: usize = 32;

fn scope(dest: &Destination, transport: Transport, duration: &str) -> Value {
    json!({"protocol":"tcp","transport":transport,"host":dest.host,"port":dest.port,
        "duration":duration,"access":ACCESS})
}

fn diagnostic_scope(dest: Option<&Destination>, transport: Transport) -> Option<Value> {
    dest.map(|d| json!({"host":d.host,"port":d.port,"protocol":"tcp","transport":transport}))
}

impl Connections {
    pub(crate) fn blocked_addresses(
        &self,
        known: &proxy::KnownAddresses,
        port: u16,
        addresses: &[std::net::SocketAddr],
    ) -> bool {
        known.overlaps(&self.decisions.lock().unwrap().blocked, port, addresses)
    }

    pub(crate) fn known(
        &mut self,
        dest: &Destination,
        transport: Transport,
    ) -> Option<proxy::Decision> {
        let decisions = self.decisions.lock().unwrap();
        if decisions.blocked.contains(dest) {
            return Some(Err(proxy::REFUSED));
        }
        if self.grants.contains_key(dest) {
            return Some(Ok(()));
        }
        if !decisions.session.contains(dest) {
            return None;
        }
        drop(decisions);
        self.record(json!({"scope":scope(dest, transport, SESSION),"status":"reused"}));
        self.grants.insert(dest.clone(), Grant::SessionReused);
        Some(Ok(()))
    }

    // Session policy can change both before review and while a confirmation
    // waits for the runtime to poll this command again.
    fn resolve_known(&mut self, dest: &Destination, transport: Transport) -> bool {
        let Some(decision) = self.known(dest, transport) else {
            return false;
        };
        self.reviewing = None;
        let _ = self.pending.remove(dest).unwrap().send(decision);
        true
    }

    fn stop_for_limit(&mut self, reason: String, plan: &ActionPlan, audit: &Value) {
        let event = Runtime::stop_on_review_limit(&reason, &self.command_cancel, plan, audit);
        self.review_limit = Some(reason);
        self.record(event);
    }

    pub(crate) fn stopped(
        &mut self,
        dest: Option<&Destination>,
        transport: Transport,
        reason: &'static str,
    ) {
        // Once the runtime takes a review, it reports interruption with the
        // full requested scope. The proxy still owns queued requests.
        if self
            .reviewing
            .as_ref()
            .is_some_and(|(target, via)| dest == Some(target) && transport == *via)
        {
            return;
        }
        self.record(json!({"scope":diagnostic_scope(dest, transport),
            "status":"stopped","error":reason}));
    }

    pub(crate) fn failure(
        &mut self,
        dest: Option<&Destination>,
        transport: Transport,
        reason: &'static str,
        refusal: bool,
    ) {
        if reason == proxy::BLOCKED
            && dest.is_some_and(|d| {
                self.report.iter().any(|e| {
                    e["status"] == "denied"
                        && e["scope"]["transport"] == json!(transport)
                        && e["scope"]["host"] == d.host
                        && e["scope"]["port"] == d.port
                })
            })
        {
            return;
        }
        let scope = diagnostic_scope(dest, transport);
        self.record(
            json!({"scope":scope,"status":if refusal {"not_run"} else {"failed"},
            "policy_refusal":refusal,"error":reason}),
        );
    }

    fn record(&mut self, event: Value) {
        // A proxy refusal must survive even when the report is already full
        // and contains a relay refusal, or changing the relay could allow replay.
        fn priority(event: &Value) -> u8 {
            if was_refused(event) {
                if event["scope"]["transport"] == "tcp_relay" {
                    2
                } else {
                    3
                }
            } else {
                u8::from(event["status"] == "failed")
            }
        }
        if self.report.contains(&event) {
            return;
        }
        if self.report.len() < MAX_REPORT {
            self.report.push(event);
        } else {
            self.report_truncated = true;
            if self.report.iter().all(|e| priority(e) < priority(&event)) {
                self.report[MAX_REPORT - 1] = event;
            }
        }
    }

    pub(crate) fn attach_report(&mut self, result: &mut Value) {
        if !self.report.is_empty() {
            result["network_requests"] = Value::Array(std::mem::take(&mut self.report));
        }
        if !std::mem::take(&mut self.report_truncated) {
            return;
        }
        result["network_requests_truncated"] = json!(true);
        // A dropped or displaced event must not hide lasting permissions.
        // Summarize only grants issued or reused by this command.
        let mut approved = BTreeSet::new();
        let mut reused = BTreeSet::new();
        for (dest, grant) in &self.grants {
            let group = match grant {
                Grant::SessionApproved => &mut approved,
                Grant::SessionReused => &mut reused,
                Grant::Command => continue,
            };
            group.insert(format!("{}:{}", dest.host, dest.port));
        }
        if !approved.is_empty() || !reused.is_empty() {
            result["session_tcp_grants"] = json!({
                "approved":approved, "reused":reused, "duration":SESSION, "access":ACCESS
            });
        }
    }
}

#[test]
fn full_report_retains_a_proxy_block_after_a_relay_denial_at_the_same_destination() {
    let dest = Destination::parse("service.test:80", None).unwrap();
    let mut connections = Connections {
        report: vec![json!({"status":"approved"}); MAX_REPORT - 1],
        ..Connections::default()
    };
    connections.record(json!({
        "scope":scope(&dest, Transport::TcpRelay, SESSION),"status":"denied"
    }));
    let old = json!({"tcp_relay":"service.test:80"});
    let new = json!({"tcp_relay":"other.test:80"});
    let can_retry = |c: &Connections| changed_refused_relay(&old, &new, &c.report);
    assert!(can_retry(&connections));
    connections.failure(Some(&dest), Transport::Proxy, proxy::BLOCKED, true);
    assert!(!can_retry(&connections));
}

#[tokio::test]
async fn tcp_denial_during_foreground_review_prevents_dispatch() {
    use super::tests::http_fixture::{Reply, Server};
    use crate::provider::Ollama;

    let dir = tempfile::tempdir().unwrap();
    let target = Server::new(|_, _| Reply::json(json!("unexpected request")));
    let url = format!("{}/file", target.url);
    let script = r#"curl -s -o /dev/null -w '%{http_code}' --unix-socket "$COGNIX_HTTP_SOCKET" --request-target "$1" http://localhost/"#;
    for (name, args) in [
        ("run_command", json!({"argv":["curl",url]})),
        ("run_command", json!({"argv":["curl","-o","file",url]})),
        ("web_search", json!({"query":"example"})),
        (
            "run_command",
            json!({"argv":["sh","-c",script,"get",url],"http_get":true}),
        ),
    ] {
        let mut rt =
            Runtime::new(dir.path(), Box::new(|_, _| false), Cancellation::default()).unwrap();
        rt.approval_mode = ApprovalMode::Auto;
        rt.set_exa_api_keys(Some("fixture-key".into()), None);
        rt.exa_fixture_endpoint = Some(format!("{}/search", target.url));
        let decisions = rt.outbound.decisions.clone();
        let reviewer = Server::new(move |_, body| {
            let evidence: Value =
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            // Simulate the proxy's refusal after preparation, before returning
            // approval for the request (not the parent broker command).
            if let Some(url) =
                evidence["prepared_action"]["prepared"]["requested_network"]["url"].as_str()
            {
                let dest = Destination::from_url(url).unwrap();
                let mut decisions = decisions.lock().unwrap();
                decisions.blocked.insert(dest.clone());
                decisions.denied.insert(dest);
            }
            Reply::json(json!({"done":true,"message":{"role":"assistant",
                "content":json!({"decision":"allow","reason":"fixture"}).to_string()}}))
        });
        rt.reviewer = Some(Reviewer::new(
            Ollama::new(
                "reviewer:local",
                &reviewer.url,
                Duration::from_secs(5),
                16384,
            )
            .unwrap(),
        ));
        rt.begin_task();
        let broker = args["http_get"] == true;
        let result = rt.execute_with_history(name, args, &[]).await;
        let event = if broker {
            assert_eq!(result["output"], "403", "{result}");
            &result["network_requests"][0]
        } else {
            &result
        };
        assert_eq!(event["automatic_review"]["decision"], "allow", "{result}");
        assert_eq!(event["policy_refusal"], true, "{result}");
        assert_eq!(event["executed"], false, "{result}");
        assert!(target.requests.lock().unwrap().is_empty());
        assert!(!dir.path().join("file").exists());
    }
}

#[tokio::test]
async fn pending_requests_share_a_decision_before_an_unrelated_review_finishes() {
    use std::task::{Context, Poll, Waker};

    let dir = tempfile::tempdir().unwrap();
    let parent = ActionPlan {
        kind: "command",
        path: None,
        preview: "test command".into(),
        evidence: json!({}),
    };
    let a = Destination::parse("a.test:443", None).unwrap();
    let b = Destination::parse("b.test:443", None).unwrap();
    for (allowed, refused_during_review) in [(false, false), (true, false), (true, true)] {
        let mut runtime =
            Runtime::new(dir.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
        let (sender, events) = mpsc::channel(4);
        let mut job = Proxy {
            runtime: tokio::runtime::Handle::current(),
            lifetime: Cancellation::default(),
            events,
            connections: Arc::new(Mutex::new(Connections {
                decisions: runtime.outbound.decisions.clone(),
                ..Connections::default()
            })),
            session: true,
        };
        let policy = Policy {
            connections: job.connections.clone(),
            addresses: Default::default(),
            lookups: Arc::default(),
            events: sender,
            lifetime: job.lifetime.clone(),
            ollama: 11434,
            fixtures: HashMap::new(),
        };
        // Poll each request to its wait point in order, with no scheduling races.
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(policy.decision(&a, Transport::Proxy));
        let mut other = Box::pin(policy.decision(&b, Transport::Proxy));
        let mut second = Box::pin(policy.decision(&a, Transport::Proxy));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let event = job.events.try_recv().unwrap();
        let review = runtime.proxy_event(&job, event, &parent).unwrap();
        assert_eq!(review.dest, a);
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        if refused_during_review {
            runtime.block_tunnels(&Fetch::parse("https://a.test/").unwrap());
        }
        Runtime::decide(
            &job.connections,
            &job.lifetime,
            review,
            Authorization::confirmed(allowed),
            None,
        );
        let event = job.events.try_recv().unwrap();
        let pending = runtime.proxy_event(&job, event, &parent).unwrap();
        assert_eq!(pending.dest, b);
        let expected = if allowed && !refused_during_review {
            Ok(())
        } else {
            Err((hyper::StatusCode::FORBIDDEN, proxy::BLOCKED))
        };
        assert_eq!(
            runtime
                .outbound
                .decisions
                .lock()
                .unwrap()
                .session
                .contains(&a),
            expected.is_ok()
        );
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(job.events.is_empty());
    }
}

impl Proxy {
    pub(super) fn pending(&self) -> bool {
        if self.lifetime.is_canceled() {
            return false;
        }
        let connections = self.connections.lock().unwrap();
        connections.confirmation.is_some()
            || (connections.reviewing.is_none() && !self.events.is_empty())
    }

    pub(super) fn report(&self, result: &mut Value) {
        let mut connections = self.connections.lock().unwrap();
        // Shutdown drops the proxy's review future before it can report a verdict.
        if result["status"] != "running" {
            if let Some(reason) = &connections.review_limit {
                if matches!(result["status"].as_str(), Some("canceled" | "stopped")) {
                    result["status"] = json!("limit_reached");
                    result["limit"] = json!(reason);
                }
            } else if let Some((dest, transport)) = connections.reviewing.take() {
                let duration = duration(self.session);
                connections.record(
                    json!({"scope":scope(&dest, transport, duration),"status":"stopped",
                    "error":"Command ended or timed out during destination approval"}),
                );
            }
        }
        connections.attach_report(result);
    }

    pub(super) fn blocks_replay(&self, previous: &Value, args: &Value) -> bool {
        // Only collection drains the report, even after the worker exits.
        let connections = self.connections.lock().unwrap();
        let events = &connections.report;
        events.iter().any(was_refused) && !changed_refused_relay(previous, args, events)
    }
}

impl Runtime {
    pub(super) fn block_tunnels(&mut self, fetch: &Fetch) {
        if let Some(dest) = Destination::from_url(fetch.url()) {
            self.outbound.decisions.lock().unwrap().blocked.insert(dest);
        }
    }

    pub(super) fn start_proxy(
        &mut self,
        command: &mut PreparedCommand,
        args: &Value,
        cancel: &Cancellation,
    ) -> Result<Proxy, String> {
        let relay = args["tcp_relay"]
            .as_str()
            .map(|s| Destination::parse(s, None))
            .transpose()?;
        let (sender, events) = mpsc::channel(128);
        let blocked: Vec<_> = self
            .denied_network_origins
            .iter()
            .map(|origin| Destination::from_url(origin).ok_or("Invalid denied origin"))
            .collect::<Result<_, _>>()?;
        self.outbound
            .decisions
            .lock()
            .unwrap()
            .blocked
            .extend(blocked);
        let lifetime = cancel.child();
        let connections = Arc::new(Mutex::new(Connections {
            decisions: self.outbound.decisions.clone(),
            command_cancel: cancel.clone(),
            task_limit: self
                .task_history
                .as_ref()
                .map(|task| task.review_limit.clone()),
            ..Connections::default()
        }));
        let policy = Policy {
            connections: connections.clone(),
            addresses: self.outbound.addresses.clone(),
            #[cfg(test)]
            lookups: self.outbound.lookups.clone(),
            events: sender,
            lifetime: lifetime.clone(),
            ollama: self.ollama_port,
            #[cfg(test)]
            fixtures: self.outbound.fixtures.clone(),
        };
        let session = Session::new(policy, relay, command.reserved_ports())
            .map_err(|e| format!("Cannot set up sandboxed command proxy. Command not run: {e}"))?;
        #[cfg(test)]
        {
            self.outbound.listener = Some(session.listener());
        }
        let runtime = session.runtime.clone();
        command.proxy = Some(session);
        Ok(Proxy {
            runtime,
            lifetime,
            events,
            connections,
            session: args["network_scope"] == "session",
        })
    }

    fn proxy_event(
        &self,
        job: &Proxy,
        Event(dest, transport): Event,
        parent: &ActionPlan,
    ) -> Option<Review> {
        {
            let mut connections = job.connections.lock().unwrap();
            if job.lifetime.is_canceled() || connections.pending[&dest].receiver_count() == 0 {
                connections.pending.remove(&dest);
                return None;
            }
            if connections.resolve_known(&dest, transport) {
                return None;
            }
            connections.reviewing = Some((dest.clone(), transport));
        }
        let duration = duration(job.session);
        let scope = scope(&dest, transport, duration);
        let plan = ActionPlan {
            kind: "network",
            path: None,
            preview: format!(
                "Public TCP to {}:{} for {duration}. HTTP, CONNECT and raw tunnels permit multiple requests and uploads without path inspection.\nRequesting command\n{}",
                dest.host, dest.port, parent.preview
            ),
            evidence: json!({"requested_network":scope,"parent":parent.evidence}),
        };
        Some(Review {
            session: job.session,
            dest,
            plan,
        })
    }

    fn decide(
        connections: &Mutex<Connections>,
        lifetime: &Cancellation,
        review: Review,
        authorization: Authorization,
        audit: Option<Value>,
    ) {
        let Review {
            session,
            dest,
            plan,
        } = review;
        let mut connections = connections.lock().unwrap();
        let mut decisions = connections.decisions.lock().unwrap();
        if lifetime.is_canceled() {
            return;
        }
        // Recheck under the session lock before applying either a verdict or
        // a prompt result. Cancellation must never become a session denial.
        if let Some(reason) = connections
            .task_limit
            .as_ref()
            .and_then(|limit| limit.reason.get())
            .cloned()
        {
            drop(decisions);
            connections.stop_for_limit(reason, &plan, audit.as_ref().unwrap_or(&Value::Null));
            return;
        }
        let mut event = json!({"scope":plan.evidence["requested_network"]});
        if let Some(audit) = audit {
            event["automatic_review"] = audit;
        }
        let decision = match authorization {
            Authorization::Approved if decisions.blocked.contains(&dest) => {
                event["status"] = json!("not_run");
                event["policy_refusal"] = json!(true);
                event["error"] = json!(proxy::BLOCKED);
                Err(proxy::REFUSED)
            }
            Authorization::Approved => {
                event["status"] = json!("approved");
                if session {
                    decisions.session.insert(dest.clone());
                }
                Ok(())
            }
            Authorization::Denied => {
                decisions.blocked.insert(dest.clone());
                decisions.denied.insert(dest.clone());
                event["status"] = json!("denied");
                event["error"] =
                    json!("Destination refused for this session. Continue independent work.");
                Err(proxy::REFUSED)
            }
            Authorization::Failed(error) => {
                event["status"] = json!("failed");
                event["executed"] = json!(false);
                event["error"] = json!(error);
                Err(proxy::REVIEW_FAILED)
            }
        };
        drop(decisions);
        let reply = connections.pending.remove(&dest).unwrap();
        connections.reviewing = None;
        if decision.is_ok() {
            connections.grants.insert(
                dest,
                if session {
                    Grant::SessionApproved
                } else {
                    Grant::Command
                },
            );
        }
        connections.record(event);
        let _ = reply.send(decision);
    }

    // Only the runtime thread may prompt or record a human decision.
    fn confirm_proxy(&mut self, job: &Proxy) -> bool {
        let mut connections = job.connections.lock().unwrap();
        let Some((review, Confirmation { digest, reason }, audit)) =
            connections.confirmation.take()
        else {
            return false;
        };
        let transport = connections.reviewing.as_ref().unwrap().1;
        if connections.resolve_known(&review.dest, transport) {
            return true;
        }
        drop(connections);
        let allowed = self.confirm(&review.plan, &digest, Some(&reason), None, &job.lifetime);
        Self::decide(
            &job.connections,
            &job.lifetime,
            review,
            Authorization::confirmed(allowed),
            Some(audit),
        );
        true
    }

    pub(super) fn poll_proxy_sync(&mut self, job: &mut Proxy, parent: &ActionPlan, args: &Value) {
        if self.confirm_proxy(job) {
            return;
        }
        if let Ok(event) = job.events.try_recv() {
            if let Some(review) = self.proxy_event(job, event, parent) {
                let digest = hash(
                    self.action_evidence("run_command", args, &review.plan)
                        .to_string()
                        .as_bytes(),
                );
                let fallback =
                    (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
                let allowed = self.confirm(&review.plan, &digest, fallback, None, &job.lifetime);
                Self::decide(
                    &job.connections,
                    &job.lifetime,
                    review,
                    Authorization::confirmed(allowed),
                    None,
                );
            }
        }
    }

    pub(super) async fn poll_proxy(
        &mut self,
        job: &mut Proxy,
        parent: &ActionPlan,
        args: &Value,
        history: &[Value],
        resumable: bool,
    ) {
        if self.confirm_proxy(job) {
            return;
        }
        let Ok(event) = job.events.try_recv() else {
            return;
        };
        let Some(review) = self.proxy_event(job, event, parent) else {
            return;
        };
        let evidence = self.action_evidence("run_command", args, &review.plan);
        // The proxy runtime belongs to the command worker. Shutting it down
        // drops the in-flight HTTP request even if the model never polls again.
        let request = self.review_action(evidence, history, &job.lifetime);
        let connections = job.connections.clone();
        let lifetime = job.lifetime.clone();
        let resolve = async move {
            let (outcome, audit) = request.await;
            match outcome {
                ReviewOutcome::Limit(reason) => {
                    connections
                        .lock()
                        .unwrap()
                        .stop_for_limit(reason, &review.plan, &audit);
                }
                ReviewOutcome::Decided(authorization) => {
                    Self::decide(&connections, &lifetime, review, authorization, Some(audit));
                }
                ReviewOutcome::AskUser(confirmation) => {
                    connections.lock().unwrap().confirmation = Some((review, confirmation, audit));
                }
            }
        };
        if resumable {
            job.runtime.spawn(resolve);
        } else {
            resolve.await;
        }
    }
}

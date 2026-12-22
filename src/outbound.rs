//! Serialize new approvals on the runtime thread. The proxy handles known
//! decisions and reports failures independently of any pending approval.
use super::*;
use commands::proxy::{self, Destination, Event, Policy, Session, Transport};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, mpsc};

#[derive(Default)]
pub(super) struct Permissions {
    session: HashSet<Destination>,
    denied: HashSet<Destination>,
    refused_get: HashSet<Destination>,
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
        if !self.session.is_empty() {
            let grants: BTreeSet<_> = self
                .session
                .iter()
                .filter(|dest| !self.refused_get.contains(dest))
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

    pub(super) fn block_tunnels(&mut self, fetch: &Fetch) {
        if let Some(dest) = Destination::from_url(fetch.url()) {
            self.refused_get.insert(dest);
        }
    }

    pub(super) fn denied(&self, fetch: &Fetch) -> bool {
        Destination::from_url(fetch.url()).is_some_and(|dest| self.denied.contains(&dest))
    }
}

// A different fixed relay is independent only when the refusal was for
// the original relay. Changing an unused relay cannot clear a proxy refusal.
pub(super) fn changed_refused_relay(previous: &Value, args: &Value, result: &Value) -> bool {
    let relay = |args: &Value| Destination::parse(args["tcp_relay"].as_str()?, None).ok();
    let (Some(old), Some(new)) = (relay(previous), relay(args)) else {
        return false;
    };
    let Some(events) = result["network_requests"].as_array() else {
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

struct Job {
    cancel: Cancellation,
    lifetime: Cancellation,
    worker: Option<JoinHandle<Result<Value, String>>>,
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
    session: HashSet<Destination>,
    pub(crate) blocked: HashSet<Destination>,
    pub(crate) pending: HashMap<Destination, broadcast::Sender<proxy::Decision>>,
    reviewing: Option<(Destination, Transport)>,
    stop_on_refusal: Option<Cancellation>,
    report: Vec<Value>,
    report_truncated: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.cancel.cancel();
            self.events.close();
            let _ = worker.join();
        }
    }
}

struct Review {
    dest: Destination,
    plan: ActionPlan,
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
    pub(crate) fn known(
        &mut self,
        dest: &Destination,
        transport: Transport,
    ) -> Option<proxy::Decision> {
        if self.blocked.contains(dest) {
            return Some(Err(proxy::REFUSED));
        }
        if self.session.remove(dest) {
            self.record(json!({"scope":scope(dest, transport, SESSION),"status":"reused"}));
            self.grants.insert(dest.clone(), Grant::SessionReused);
        }
        self.grants.contains_key(dest).then_some(Ok(()))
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
        if was_refused(&event) {
            if let Some(cancel) = &self.stop_on_refusal {
                cancel.cancel();
            }
        }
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
        if !self.report_truncated {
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
    let can_retry =
        |c: &Connections| changed_refused_relay(&old, &new, &json!({"network_requests":c.report}));
    assert!(can_retry(&connections));
    connections.failure(Some(&dest), Transport::Proxy, proxy::BLOCKED, true);
    assert!(!can_retry(&connections));
}

#[test]
fn pending_requests_share_a_decision_before_an_unrelated_review_finishes() {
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
    for allowed in [false, true] {
        let mut runtime =
            Runtime::new(dir.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
        let (sender, events) = mpsc::channel(4);
        let mut job = Job {
            cancel: Cancellation::default(),
            lifetime: Cancellation::default(),
            worker: None,
            events,
            connections: Arc::default(),
            session: false,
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
        runtime.decide(&job, review, Authorization::confirmed(allowed), None);
        let event = job.events.try_recv().unwrap();
        let pending = runtime.proxy_event(&job, event, &parent).unwrap();
        assert_eq!(pending.dest, b);
        let expected = if allowed {
            Ok(())
        } else {
            Err((hyper::StatusCode::FORBIDDEN, proxy::BLOCKED))
        };
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(job.events.is_empty());
    }
}

impl Job {
    fn finish(mut self) -> Result<Value, String> {
        let mut result = self
            .worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "Command worker failed")??;
        self.connections.lock().unwrap().attach_report(&mut result);
        Ok(result)
    }
}

impl Runtime {
    fn start_proxy(&mut self, mut command: PreparedCommand, args: &Value) -> Result<Job, String> {
        self.check_command_root()?;
        let relay = args["tcp_relay"]
            .as_str()
            .map(|s| Destination::parse(s, None))
            .transpose()?;
        let (sender, events) = mpsc::channel(128);
        let mut blocked: HashSet<_> = self
            .denied_network_origins
            .iter()
            .map(|origin| Destination::from_url(origin).ok_or("Invalid denied origin"))
            .collect::<Result<_, _>>()?;
        blocked.extend(
            self.outbound
                .refused_get
                .iter()
                .chain(&self.outbound.denied)
                .cloned(),
        );
        let cancel = self.cancel.child();
        let lifetime = cancel.child();
        let connections = Arc::new(Mutex::new(Connections {
            session: self.outbound.session.clone(),
            blocked,
            stop_on_refusal: self
                .task_history
                .as_ref()
                .filter(|t| t.stop_on_denial)
                .map(|_| cancel.clone()),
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
        command.proxy = Some(session);
        let process = cancel.clone();
        let timeout = self.timeout;
        let limit = self.output_limit;
        #[cfg(test)]
        let interrupt = commands::INTERRUPT_AT.take();
        let worker = thread::Builder::new()
            .spawn(move || {
                #[cfg(test)]
                commands::INTERRUPT_AT.set(interrupt);
                commands::run_prepared(command, &process, timeout, limit)
            })
            .map_err(err)?;
        Ok(Job {
            cancel,
            lifetime,
            worker: Some(worker),
            events,
            connections,
            session: args["network_scope"] == "session",
        })
    }

    fn proxy_event(
        &self,
        job: &Job,
        Event(dest, transport): Event,
        parent: &ActionPlan,
    ) -> Option<Review> {
        {
            let mut connections = job.connections.lock().unwrap();
            if job.lifetime.is_canceled() || connections.pending[&dest].receiver_count() == 0 {
                connections.pending.remove(&dest);
                return None;
            }
            connections.reviewing = Some((dest.clone(), transport));
        }
        let duration = if job.session {
            SESSION
        } else {
            "this command and children only"
        };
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
        Some(Review { dest, plan })
    }

    fn decide(
        &mut self,
        job: &Job,
        review: Review,
        authorization: Authorization,
        audit: Option<Value>,
    ) {
        let Review { dest, plan } = review;
        let mut connections = job.connections.lock().unwrap();
        let reply = connections.pending.remove(&dest).unwrap();
        if job.lifetime.is_canceled() {
            // Keep ownership through shutdown, even if the transfer drops later.
            connections.record(
                json!({"scope":plan.evidence["requested_network"],"status":"stopped",
                "error":"Command ended or timed out during destination approval"}),
            );
            return;
        }
        connections.reviewing = None;
        let mut event = json!({"scope":plan.evidence["requested_network"]});
        if let Some(audit) = audit {
            event["automatic_review"] = audit;
        }
        let decision = match authorization {
            Authorization::Approved => {
                event["status"] = json!("approved");
                let grant = if job.session {
                    self.outbound.session.insert(dest.clone());
                    Grant::SessionApproved
                } else {
                    Grant::Command
                };
                connections.grants.insert(dest, grant);
                Ok(())
            }
            Authorization::Denied => {
                connections.blocked.insert(dest.clone());
                self.outbound.denied.insert(dest);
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
        connections.record(event);
        let _ = reply.send(decision);
    }

    pub(super) fn serve_proxy_sync(
        &mut self,
        command: PreparedCommand,
        parent: &ActionPlan,
        args: &Value,
    ) -> Result<Value, String> {
        let mut job = self.start_proxy(command, args)?;
        // Manual execution can also be called inside a Tokio runtime.
        // blocking_recv would panic in that context.
        loop {
            let event = match job.events.try_recv() {
                Ok(event) => event,
                Err(mpsc::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            };
            if let Some(review) = self.proxy_event(&job, event, parent) {
                let digest = hash(
                    self.action_evidence("run_command", args, &review.plan)
                        .to_string()
                        .as_bytes(),
                );
                let fallback =
                    (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
                let allowed = self.confirm(&review.plan, &digest, fallback, None, &job.lifetime);
                self.decide(&job, review, Authorization::confirmed(allowed), None);
            }
        }
        job.finish()
    }

    pub(super) async fn serve_proxy(
        &mut self,
        command: PreparedCommand,
        parent: &ActionPlan,
        args: &Value,
        history: &[Value],
    ) -> Result<Value, String> {
        let mut job = self.start_proxy(command, args)?;
        while let Some(event) = job.events.recv().await {
            if let Some(review) = self.proxy_event(&job, event, parent) {
                let evidence = self.action_evidence("run_command", args, &review.plan);
                let (authorization, audit) = self
                    .authorize(&review.plan, evidence, history, None, &job.lifetime)
                    .await;
                if let Some(event) = self.stop_on_review_limit(&job.cancel, &review.plan, &audit) {
                    job.connections.lock().unwrap().record(event);
                    break;
                }
                self.decide(&job, review, authorization, Some(audit));
            }
        }
        job.finish()
    }
}

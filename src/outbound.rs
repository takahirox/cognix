//! One worker serializes automatic destination reviews. The proxy handles known
//! decisions and reports failures independently of any pending approval.
use super::*;
use commands::proxy::{self, Destination, Event, Policy, Session, Transport};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Default)]
pub(super) struct Permissions {
    grants: Arc<Mutex<Grants>>,
    worker: Option<mpsc::Sender<Event>>,
    inputs: Arc<Mutex<ReviewInputs>>,
    addresses: proxy::KnownAddresses,
    #[cfg(test)]
    pub(super) lookups: Arc<Mutex<Vec<Destination>>>,
    #[cfg(test)]
    pub(super) fixtures: HashMap<Destination, std::net::SocketAddr>,
    #[cfg(test)]
    pub(super) listener: Option<std::sync::Weak<tokio::net::TcpListener>>,
}

#[derive(Default)]
struct Grants {
    session: HashSet<Destination>,
    denied: HashSet<Destination>,
    refused_get: HashSet<Destination>,
    running: Vec<std::sync::Weak<Mutex<Connections>>>,
}

impl Grants {
    fn block(&self, dest: &Destination) {
        for connections in self.running.iter().filter_map(std::sync::Weak::upgrade) {
            connections.lock().unwrap().blocked.insert(dest.clone());
        }
    }
}

impl Permissions {
    #[cfg(test)]
    pub(super) fn queued_reviews(&self) -> usize {
        let worker = self.worker.as_ref().unwrap();
        worker.max_capacity() - worker.capacity()
    }

    pub(super) fn record_decisions(&self, decisions: &[Value]) {
        if self.worker.is_some() {
            self.inputs.lock().unwrap().required["recorded_human_decisions"] = json!(decisions);
        }
    }

    pub(super) fn describe_session(&self, plan: &mut ActionPlan) {
        let access = "Public TCP requires destination approval. TLS clients can use the macOS certificate validation service.";
        plan.preview.push_str(&format!("\n{access}"));
        plan.evidence["proxy"] = json!(access);
        let policy = self.grants.lock().unwrap();
        if !policy.session.is_empty() {
            let grants: BTreeSet<_> = policy
                .session
                .iter()
                .filter(|dest| !policy.refused_get.contains(dest))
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
            .is_some_and(|dest| self.grants.lock().unwrap().denied.contains(&dest))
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
    events: Option<mpsc::Receiver<Event>>,
    job: Arc<Job>,
}

struct Job {
    lifetime: Cancellation,
    grants: Arc<Mutex<Grants>>,
    connections: Arc<Mutex<Connections>>,
    session: bool,
}

pub(crate) struct Automatic {
    job: Arc<Job>,
    cancel: Cancellation,
    parent: ActionPlan,
    action: Value,
    reviewer: Reviewer,
    inputs: Arc<Mutex<ReviewInputs>>,
    limit: Option<Arc<OnceLock<ReviewLimit>>>,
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
    waiting: bool,
    yield_at: Option<Instant>,
    confirmation: Option<(ActionPlan, Value, oneshot::Sender<Authorization>)>,
    report: Vec<Value>,
    report_truncated: bool,
}

struct Review {
    foreground: bool,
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

#[test]
fn pending_requests_share_a_decision_before_an_unrelated_review_finishes() {
    use std::task::{Context, Poll, Waker};

    let parent = ActionPlan {
        kind: "command",
        path: None,
        preview: "test command".into(),
        evidence: json!({}),
    };
    let a = Destination::parse("a.test:443", None).unwrap();
    let b = Destination::parse("b.test:443", None).unwrap();
    for allowed in [false, true] {
        let (sender, mut events) = mpsc::channel(4);
        let job = Job {
            lifetime: Cancellation::default(),
            grants: Arc::default(),
            connections: Arc::default(),
            session: false,
        };
        let policy = Policy {
            connections: job.connections.clone(),
            addresses: Default::default(),
            lookups: Arc::default(),
            events: sender,
            automatic: None,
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
        let event = events.try_recv().unwrap();
        let review = job.proxy_event(event, &parent).unwrap();
        assert_eq!(review.dest, a);
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        job.decide(review, Authorization::confirmed(allowed), None);
        let event = events.try_recv().unwrap();
        let pending = job.proxy_event(event, &parent).unwrap();
        assert_eq!(pending.dest, b);
        let expected = if allowed {
            Ok(())
        } else {
            Err((hyper::StatusCode::FORBIDDEN, proxy::BLOCKED))
        };
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(expected));
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert!(events.is_empty());
    }
}

impl Proxy {
    pub(super) fn begin_wait(&self, yield_at: Option<Instant>) {
        let mut connections = self.job.connections.lock().unwrap();
        connections.waiting = true;
        connections.yield_at = yield_at;
    }

    pub(super) fn pending(&self) -> bool {
        !self.job.lifetime.is_canceled()
            && self
                .events
                .as_ref()
                .is_some_and(|events| !events.is_empty())
    }

    pub(super) fn report(&self, result: &mut Value) {
        let mut connections = self.job.connections.lock().unwrap();
        connections.waiting = false;
        // Cleanup can collect the command before the reviewer observes cancellation.
        if self.job.lifetime.is_canceled()
            && !connections
                .report
                .iter()
                .any(|event| event["status"] == "limit_reached")
        {
            if let Some((dest, transport)) = connections.reviewing.take() {
                let scope = scope(&dest, transport, self.job.duration());
                connections.record(json!({"scope":scope,"status":"stopped",
                    "error":"Command ended or timed out during destination approval"}));
            }
        }
        connections.attach_report(result);
    }

    pub(super) fn blocks_replay(&self, previous: &Value, args: &Value) -> bool {
        // Only collection drains the report, even after the worker exits.
        let connections = self.job.connections.lock().unwrap();
        let events = &connections.report;
        events.iter().any(was_refused) && !changed_refused_relay(previous, args, events)
    }
}

impl Runtime {
    pub(super) fn block_tunnels(&mut self, fetch: &Fetch) {
        if let Some(dest) = Destination::from_url(fetch.url()) {
            let mut grants = self.outbound.grants.lock().unwrap();
            grants.block(&dest);
            grants.refused_get.insert(dest);
        }
    }

    pub(super) fn update_destination_inputs(&self, history: &[Value]) {
        let inputs = self.review_inputs(history);
        *self.outbound.inputs.lock().unwrap() = inputs;
    }

    pub(super) fn start_proxy(
        &mut self,
        command: &mut PreparedCommand,
        parent: &ActionPlan,
        args: &Value,
        cancel: &Cancellation,
        history: Option<&[Value]>,
    ) -> Result<Proxy, String> {
        let relay = args["tcp_relay"]
            .as_str()
            .map(|s| Destination::parse(s, None))
            .transpose()?;
        let mut blocked: HashSet<_> = self
            .denied_network_origins
            .iter()
            .map(|origin| Destination::from_url(origin).ok_or("Invalid denied origin"))
            .collect::<Result<_, _>>()?;
        let mut grants = self.outbound.grants.lock().unwrap();
        blocked.extend(grants.refused_get.iter().chain(&grants.denied).cloned());
        let lifetime = cancel.child();
        let connections = Arc::new(Mutex::new(Connections {
            session: grants.session.clone(),
            blocked,
            waiting: true,
            ..Connections::default()
        }));
        grants.running.retain(|job| job.strong_count() != 0);
        grants.running.push(Arc::downgrade(&connections));
        drop(grants);
        let job = Arc::new(Job {
            lifetime: lifetime.clone(),
            connections: connections.clone(),
            grants: self.outbound.grants.clone(),
            session: args["network_scope"] == "session",
        });
        let (sender, events, automatic) = if let Some(history) = history {
            self.update_destination_inputs(history);
            let sender = self
                .outbound
                .worker
                .get_or_insert_with(|| {
                    let (sender, events) = mpsc::channel(128);
                    tokio::spawn(Automatic::run(events));
                    sender
                })
                .clone();
            // The command and its effective policy are fixed at launch. The
            // worker fills in the requested scope before budgeting and hashing.
            let plan = ActionPlan {
                kind: "network",
                path: None,
                preview: String::new(),
                evidence: json!({"parent":parent.evidence}),
            };
            let automatic = Automatic {
                job: job.clone(),
                cancel: cancel.clone(),
                parent: parent.clone(),
                action: self.action_evidence("run_command", args, &plan),
                reviewer: self.reviewer.clone().unwrap(),
                inputs: self.outbound.inputs.clone(),
                limit: self
                    .task_history
                    .as_ref()
                    .map(|task| task.review_limit.clone()),
            };
            (sender, None, Some(Arc::new(automatic)))
        } else {
            let (sender, events) = mpsc::channel(128);
            (sender, Some(events), None)
        };
        let policy = Policy {
            connections: connections.clone(),
            addresses: self.outbound.addresses.clone(),
            #[cfg(test)]
            lookups: self.outbound.lookups.clone(),
            events: sender,
            automatic,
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
        Ok(Proxy { events, job })
    }
}

impl Job {
    fn duration(&self) -> &'static str {
        if self.session {
            SESSION
        } else {
            "this command and children only"
        }
    }

    fn proxy_event(&self, Event(dest, transport, _): Event, parent: &ActionPlan) -> Option<Review> {
        let foreground = {
            let grants = self.grants.lock().unwrap();
            let mut connections = self.connections.lock().unwrap();
            if self.lifetime.is_canceled() || connections.pending[&dest].receiver_count() == 0 {
                connections.pending.remove(&dest);
                return None;
            }
            // A different command may have received a decision while this
            // process was between waits. Check current session policy first.
            if grants.session.contains(&dest) {
                connections.session.insert(dest.clone());
            }
            if let Some(decision) = connections.known(&dest, transport) {
                let _ = connections.pending.remove(&dest).unwrap().send(decision);
                return None;
            }
            connections.reviewing = Some((dest.clone(), transport));
            // The worker can start the next review before the wait loop
            // observes the previous decision. Only the active one extends a wait.
            if connections.yield_at.is_some_and(|at| Instant::now() >= at) {
                connections.waiting = false;
            }
            connections.waiting
        };
        let duration = self.duration();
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
            foreground,
            dest,
            plan,
        })
    }

    fn decide(&self, review: Review, authorization: Authorization, audit: Option<Value>) {
        let Review { dest, plan, .. } = review;
        let mut grants = self.grants.lock().unwrap();
        let mut connections = self.connections.lock().unwrap();
        let reply = connections.pending.remove(&dest).unwrap();
        if self.lifetime.is_canceled() {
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
                let grant = if self.session {
                    grants.session.insert(dest.clone());
                    Grant::SessionApproved
                } else {
                    Grant::Command
                };
                connections.grants.insert(dest.clone(), grant);
                Ok(())
            }
            Authorization::Denied => {
                connections.blocked.insert(dest.clone());
                grants.denied.insert(dest.clone());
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
        drop(connections);
        if decision == Err(proxy::REFUSED) {
            grants.block(&dest);
        }
        let _ = reply.send(decision);
    }
}

impl Runtime {
    pub(super) fn poll_proxy_sync(&mut self, proxy: &mut Proxy, parent: &ActionPlan, args: &Value) {
        let job = &proxy.job;
        if let Ok(event) = proxy.events.as_mut().unwrap().try_recv() {
            if let Some(review) = job.proxy_event(event, parent) {
                let digest = hash(
                    self.action_evidence("run_command", args, &review.plan)
                        .to_string()
                        .as_bytes(),
                );
                let fallback =
                    (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
                let allowed = self.confirm(&review.plan, &digest, fallback, None, &job.lifetime);
                job.decide(review, Authorization::confirmed(allowed), None);
            }
        }
    }

    pub(super) fn poll_confirmation(&mut self, proxy: &Proxy) -> bool {
        let mut connections = proxy.job.connections.lock().unwrap();
        if !connections.waiting || connections.reviewing.is_none() {
            return false;
        }
        if let Some((plan, audit, reply)) = connections.confirmation.take() {
            drop(connections);
            let answer = self.confirm_review(&plan, &audit, None, &proxy.job.lifetime);
            let _ = reply.send(answer);
        }
        true
    }
}

impl Automatic {
    async fn run(mut events: mpsc::Receiver<Event>) {
        while let Some(mut event) = events.recv().await {
            let auto = event.2.take().unwrap();
            if let Some(review) = auto.job.proxy_event(event, &auto.parent) {
                auto.review(review).await;
            }
        }
    }

    async fn review(&self, review: Review) {
        let mut action = self.action.clone();
        action["prepared"] = review.plan.evidence.clone();
        action["effective_policy"]["additional_network_permission"] =
            review.plan.evidence["requested_network"].clone();
        let context =
            Runtime::with_action(&self.reviewer, action, self.inputs.lock().unwrap().clone());
        let (decision, audit) = Runtime::review_action(
            &self.reviewer,
            context,
            self.limit.as_deref(),
            review.foreground,
            &self.job.lifetime,
        )
        .await;
        if let Some(limit) = self
            .limit
            .as_ref()
            .and_then(|limit| limit.get())
            .filter(|limit| review.foreground && limit.foreground)
        {
            let mut connections = self.job.connections.lock().unwrap();
            connections.record(Runtime::stop_on_review_limit(
                &limit.reason,
                &self.cancel,
                &review.plan,
                &audit,
            ));
            return;
        }
        let authorization = if let Some(authorization) = decision {
            authorization
        } else {
            // Human confirmation belongs to the next wait, never the model stream.
            let (reply, answer) = oneshot::channel();
            self.job.connections.lock().unwrap().confirmation =
                Some((review.plan.clone(), audit.clone(), reply));
            tokio::select! {
                Ok(answer) = answer => answer,
                _ = self.job.lifetime.wait() => return,
            }
        };
        self.job.decide(review, authorization, Some(audit));
    }
}

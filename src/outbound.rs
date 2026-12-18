//! Serialize destination decisions on the runtime thread while the command
//! and its concurrent streams continue independently. No model history is
//! used as a grant cache.
use super::*;
use commands::proxy::{self, Destination, Event, Policy, Session};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub(super) struct Permissions {
    session: HashSet<Destination>,
    denied: HashSet<Destination>,
    refused_get: HashSet<Destination>,
    #[cfg(test)]
    pub(super) fixtures: HashMap<Destination, std::net::SocketAddr>,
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

struct Job {
    cancel: Cancellation,
    lifetime: Cancellation,
    worker: Option<JoinHandle<Result<Value, String>>>,
    events: mpsc::Receiver<Event>,
    grants: HashSet<Destination>,
    blocked: Arc<Vec<Destination>>,
    session: bool,
    report: Vec<Value>,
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
    reply: oneshot::Sender<proxy::Decision>,
    plan: ActionPlan,
}

impl Job {
    fn record(&mut self, event: Value) {
        // Bound evidence, never the number of transfers. Retain refusals
        // even after a command has filled its ordinary diagnostic budget.
        if self.report.contains(&event) {
            return;
        }
        if self.report.len() < 32 {
            self.report.push(event);
        } else if was_refused(&event) && !self.report.iter().any(was_refused)
            || event["status"] == "failed"
                && !self
                    .report
                    .iter()
                    .any(|e| was_refused(e) || e["status"] == "failed")
        {
            self.report[31] = event;
        }
    }

    fn finish(mut self) -> Result<Value, String> {
        let mut result = self
            .worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "Command worker failed")??;
        if !self.report.is_empty() {
            result["network_requests"] = json!(std::mem::take(&mut self.report));
        }
        Ok(result)
    }
}

impl Runtime {
    fn start_proxy(&self, mut command: PreparedCommand, args: &Value) -> Result<Job, String> {
        self.check_command_root()?;
        let relay = args["tcp_relay"]
            .as_str()
            .map(|s| Destination::parse(s, None))
            .transpose()?;
        let (sender, events) = mpsc::channel(128);
        let mut blocked: Vec<_> = self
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
        let policy = Policy {
            events: sender,
            lifetime: lifetime.clone(),
            ollama: self.ollama_port,
            #[cfg(test)]
            fixtures: self.outbound.fixtures.clone(),
        };
        command.proxy =
            Some(Session::new(policy, relay).map_err(|e| {
                format!("Cannot set up sandboxed command proxy. Command not run: {e}")
            })?);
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
            grants: HashSet::new(),
            blocked: Arc::new(blocked),
            session: args["network_scope"] == "session",
            report: Vec::new(),
        })
    }

    fn stop_on_refusal(&self, job: &Job) {
        if self.task_history.as_ref().is_some_and(|t| t.stop_on_denial) {
            job.cancel.cancel();
        }
    }

    fn proxy_event(&self, job: &mut Job, event: Event, parent: &ActionPlan) -> Option<Review> {
        let (dest, reply) = match event {
            Event::Failure(dest, reason, refusal) => {
                if refusal {
                    self.stop_on_refusal(job);
                }
                if reason == proxy::BLOCKED
                    && dest.as_ref().is_some_and(|d| {
                        job.report.iter().any(|e| {
                            e["status"] == "denied"
                                && e["scope"]["host"] == d.host
                                && e["scope"]["port"] == d.port
                        })
                    })
                {
                    return None;
                }
                let scope = dest.map(|d| json!({"host":d.host,"port":d.port,"protocol":"tcp"}));
                job.record(
                    json!({"scope":scope,"status":if refusal {"not_run"} else {"failed"},
                    "policy_refusal":refusal,"error":reason}),
                );
                return None;
            }
            Event::Review(dest, reply) => (dest, reply),
        };
        if job.lifetime.is_canceled() || reply.is_closed() {
            return None;
        }
        if job.blocked.contains(&dest) {
            let _ = reply.send(Err(proxy::BLOCKED));
            return None;
        }
        if job.grants.contains(&dest) {
            let _ = reply.send(Ok(job.blocked.clone()));
            return None;
        }
        let reused = self.outbound.session.contains(&dest);
        let duration = if job.session || reused {
            "all ordinary sandboxed commands and children for this session"
        } else {
            "this command and children only"
        };
        let scope = json!({"protocol":"tcp","transport":"proxy","host":dest.host,"port":dest.port,
            "duration":duration,"access":"Public TCP including HTTP and CONNECT, multiple requests and uploads, no path or TLS inspection"});
        if reused {
            job.record(json!({"scope":scope,"status":"reused"}));
            job.grants.insert(dest);
            let _ = reply.send(Ok(job.blocked.clone()));
            return None;
        }
        let plan = ActionPlan {
            kind: "network",
            path: None,
            preview: format!(
                "Public TCP to {}:{} for {duration}. HTTP, CONNECT and raw tunnels permit multiple requests and uploads without path inspection.\nRequesting command\n{}",
                dest.host, dest.port, parent.preview
            ),
            evidence: json!({"requested_network":scope,"parent":parent.evidence}),
        };
        Some(Review { dest, reply, plan })
    }

    fn decide(&mut self, job: &mut Job, review: Review, allowed: bool, audit: Option<Value>) {
        let Review { dest, reply, plan } = review;
        if job.lifetime.is_canceled() {
            job.record(
                json!({"scope":plan.evidence["requested_network"],"status":"stopped",
                "error":"Command ended or timed out during destination approval"}),
            );
            return;
        }
        let mut event = json!({"scope":plan.evidence["requested_network"],
            "status":if allowed {"approved"} else {"denied"}});
        if let Some(audit) = audit {
            event["automatic_review"] = audit;
        }
        if allowed {
            if job.session {
                self.outbound.session.insert(dest.clone());
            }
            job.grants.insert(dest);
        } else {
            Arc::make_mut(&mut job.blocked).push(dest.clone());
            self.outbound.denied.insert(dest);
            event["error"] =
                json!("Destination refused for this session. Continue independent work.");
            self.stop_on_refusal(job);
        }
        job.record(event);
        let _ = reply.send(if allowed {
            Ok(job.blocked.clone())
        } else {
            Err(proxy::BLOCKED)
        });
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
            if let Some(review) = self.proxy_event(&mut job, event, parent) {
                let digest = hash(
                    self.action_evidence("run_command", args, &review.plan)
                        .to_string()
                        .as_bytes(),
                );
                let fallback =
                    (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
                let allowed = self.confirm(&review.plan, &digest, fallback, None, &job.lifetime);
                self.decide(&mut job, review, allowed, None);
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
            if let Some(review) = self.proxy_event(&mut job, event, parent) {
                let evidence = self.action_evidence("run_command", args, &review.plan);
                let (allowed, audit) = self
                    .authorize(&review.plan, evidence, history, None, &job.lifetime)
                    .await;
                self.decide(&mut job, review, allowed, Some(audit));
            }
        }
        job.finish()
    }
}

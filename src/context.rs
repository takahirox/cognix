//! A session-local view for inference. The original transcript remains the source for review.
use crate::{Error, provider::Usage};
use serde_json::{Value, json};

const RECOVERY: &str = "\nA response was cut off. For the rest of this task, use tool results to identify only unfinished work. Return one smaller complete action or a short answer. Never continue partial arguments, replay committed changes or retry a denial.";
const REPEATED: &str =
    " Use the smallest verifiable step, such as one short edit, or report what remains blocked.";

// Estimate serialized JSON including arguments and escaping. Allow extra framing for
// the model template. This is deliberately independent of the reviewer's byte cap.
fn tokens(serialized: &str) -> usize {
    let mut ascii: usize = 0;
    let mut other = 0;
    for c in serialized.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(3) + other
}

fn message_size(message: &Value) -> (usize, usize) {
    let serialized = message.to_string();
    (tokens(&serialized) + 8, serialized.len())
}

fn message_tokens(message: &Value) -> usize {
    message_size(message).0
}

#[derive(Default)]
pub(crate) struct Context {
    pub messages: Vec<Value>,
    capacity: usize,
    reserve: usize,
    schemas: usize,
    // Maximum credit for each message if it is later shortened.
    costs: Vec<usize>,
    measured_len: usize,
    compacted_since_measurement: bool,
    used: usize,
    next: usize,
    recovery: usize,
    recovery_cost: usize,
}

impl Context {
    pub fn new(tools: &Value, capacity: usize, reserve: usize) -> Self {
        let schemas = tokens(&tools.to_string()) + 128;
        Self {
            capacity,
            reserve,
            schemas,
            used: schemas,
            ..Self::default()
        }
    }

    pub fn begin_turn(
        &mut self,
        history: &[Value],
        tools: &Value,
        capacity: usize,
        reserve: usize,
    ) {
        // Agent callers can replace the transcript. Reuse measurements only for
        // the same working prefix, including messages shortened on earlier turns.
        if history.len() < self.messages.len()
            || self
                .messages
                .iter()
                .zip(history)
                .enumerate()
                .any(|(i, (view, original))| {
                    view != original && (i >= self.next || compact(original).as_ref() != Some(view))
                })
        {
            *self = Self::new(tools, capacity, reserve);
            return;
        }
        let schemas = tokens(&tools.to_string()) + 128;
        if schemas != self.schemas {
            self.used = self
                .used
                .saturating_sub(self.schemas)
                .saturating_add(schemas);
            self.schemas = schemas;
        }
        self.capacity = capacity;
        self.reserve = reserve;
    }

    pub fn allowance(&self, target: usize) -> usize {
        target.min(self.capacity.saturating_sub(self.used))
    }

    pub fn budget(&self, allowance: usize) -> String {
        format!(
            "estimated prompt usage {} tokens, {} reserved for output, {} remaining of {}",
            self.used,
            allowance,
            self.capacity
                .saturating_sub(self.used)
                .saturating_sub(allowance),
            self.capacity
        )
    }

    pub fn append(&mut self, message: &Value, generated: Option<usize>) {
        let cost = generated.map_or_else(|| message_tokens(message), |n| n.saturating_add(8));
        self.costs.push(cost);
        self.used = self.used.saturating_add(cost);
        self.messages.push(message.clone());
    }

    pub fn observe(&mut self, usage: Usage) -> String {
        if let Some(prompt) = usage.prompt {
            let added = &mut self.costs[self.measured_len..];
            let recovery_only =
                self.recovery > 0 && added.is_empty() && !self.compacted_since_measurement;
            if prompt > self.used && recovery_only {
                // Removing the instruction must restore the measured prefix.
                self.recovery_cost += prompt - self.used;
            } else if prompt > self.used {
                // Ollama measures the whole prompt. Apportion extra growth
                // by the new messages' costs, leaving the prefix untouched.
                let mut extra = prompt - self.used;
                let mut remaining: usize = added.iter().sum();
                for cost in added {
                    let share = (extra as u128 * *cost as u128 / remaining as u128) as usize;
                    remaining -= *cost;
                    *cost += share;
                    extra -= share;
                }
            } else {
                // Reduce estimated growth before crediting the recovery instruction.
                let mut excess = self.used - prompt;
                for cost in added
                    .iter_mut()
                    .rev()
                    .chain(std::iter::once(&mut self.recovery_cost))
                {
                    let reduction = excess.min(*cost);
                    *cost -= reduction;
                    excess -= reduction;
                }
            }
            self.measured_len = self.messages.len();
            self.compacted_since_measurement = false;
            self.used = prompt;
        }
        let prompt = usage
            .prompt
            .map_or_else(|| format!("{} (estimated)", self.used), |n| n.to_string());
        let Some(generated) = usage.generated else {
            let remaining = self.capacity.saturating_sub(self.used);
            return format!(
                "prompt {prompt} tokens, {remaining} of {} remaining before generation. Generated count unavailable",
                self.capacity
            );
        };
        let used = self.used.saturating_add(generated);
        format!(
            "prompt {prompt}, generated {generated}, used {used}, remaining {} of {} tokens{}",
            self.capacity.saturating_sub(used),
            self.capacity,
            if usage.prompt.is_none() {
                " (estimated)"
            } else {
                " (provider counts)"
            }
        )
    }

    fn fits(&self) -> bool {
        self.used <= self.capacity && self.reserve <= self.capacity - self.used
    }

    pub fn set_recovery(&mut self, history: &[Value], recovery: usize) {
        if recovery != self.recovery {
            self.recovery = recovery;
            let previous = message_tokens(&self.messages[0]);
            self.messages[0] = history[0].clone();
            if recovery > 0 {
                let system = history[0]["content"].as_str().unwrap();
                let extra = if recovery > 1 { REPEATED } else { "" };
                self.messages[0]["content"] = json!(format!("{system}{RECOVERY}{extra}"));
                let added = message_tokens(&self.messages[0]) - previous;
                self.recovery_cost += added;
                self.used = self.used.saturating_add(added);
            } else {
                self.used = self.used.saturating_sub(self.recovery_cost);
                self.recovery_cost = 0;
            }
        }
    }

    pub fn prepare(&mut self, history: &[Value], recovery: usize) -> Result<bool, Error> {
        for message in &history[self.messages.len()..] {
            self.append(message, None);
        }
        self.set_recovery(history, recovery);
        if self.fits() {
            return Ok(false);
        }
        if self.compact_history(false) {
            return Ok(true);
        }
        Err(Error::Context(format!(
            "Local context limit after compaction: {}. Reduce --num-predict or increase --num-ctx within model capacity. Execution evidence preserved.",
            self.budget(self.reserve)
        )))
    }

    pub fn compact_after_rejection(&mut self) -> bool {
        // The estimate already fit, so there is no reliable target. Shorten all
        // remaining eligible messages once. A second rejection cannot retry
        // without new history.
        self.compact_history(true)
    }

    fn compact_history(&mut self, exhaust_history: bool) -> bool {
        let mut shortened = false;
        while self.next < self.messages.len() {
            let index = self.next;
            self.next += 1;
            let message = &self.messages[index];
            let Some(shorter) = compact(message) else {
                continue;
            };
            let (before, original_bytes) = message_size(message);
            let (after, retained_bytes) = message_size(&shorter);
            // Measured growth can be smaller than even the excerpt's estimate.
            let cost = self.costs[index];
            if after >= before || after > cost {
                continue;
            }
            self.messages[index] = shorter;
            self.compacted_since_measurement = true;
            shortened = true;
            // Keep the provider's count for the unchanged prefix and the
            // costs already charged for later messages. Re-estimating either
            // can reject a fitting request. Credit at most this message's
            // assigned cost and one token per removed JSON byte.
            let removed = original_bytes.saturating_sub(retained_bytes);
            self.costs[index] = after.max(cost.saturating_sub(removed));
            self.used = self
                .used
                .saturating_sub(cost)
                .saturating_add(self.costs[index]);
            if !exhaust_history && self.fits() {
                break;
            }
        }
        shortened && self.fits()
    }
}

fn excerpt(text: &str) -> String {
    let head: String = text.chars().take(192).collect();
    let tail: String = text.chars().rev().take(192).collect();
    format!(
        "{head}\n[... omitted ...]\n{}",
        tail.chars().rev().collect::<String>()
    )
}

fn compact_patch_text(args: &mut Value) {
    for key in ["old_text", "new_text", "content"] {
        if let Some(text) = args
            .get_mut(key)
            .filter(|v| v.as_str().is_some_and(|s| s.len() > 256))
        {
            *text = json!("[patch text omitted from history]");
        }
    }
}

// Keep every role, call ID and result in order. Never turn tool data into instructions.
// Keep user corrections and assistant plans verbatim, eliding bulky implementation data.
fn compact(message: &Value) -> Option<Value> {
    match message["role"].as_str()? {
        "assistant" => {
            let mut copy = message.clone();
            copy.as_object_mut()?.remove("thinking");
            if let Some(calls) = copy.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    let Some(args) = call.pointer_mut("/function/arguments") else {
                        continue;
                    };
                    if let Some(changes) = args.get_mut("changes").and_then(Value::as_array_mut) {
                        for change in changes {
                            compact_patch_text(change);
                            if let Some(edits) =
                                change.get_mut("edits").and_then(Value::as_array_mut)
                            {
                                for edit in edits {
                                    compact_patch_text(edit);
                                }
                            }
                        }
                    }
                    if let Some(argv) = args.get_mut("argv").and_then(Value::as_array_mut) {
                        for arg in argv {
                            if arg.as_str().is_some_and(|s| s.len() > 1024) {
                                *arg = json!("[long argument omitted from history]");
                            }
                        }
                    }
                }
            }
            Some(copy)
        }
        "tool" => {
            let mut result: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
            let fields = result.as_object_mut()?;
            for key in ["output", "content"] {
                if let Some(output) = fields
                    .get_mut(key)
                    .filter(|v| v.as_str().is_some_and(|s| s.chars().count() > 420))
                {
                    *output = json!(excerpt(output.as_str()?));
                }
            }
            // Do not truncate URLs into a different destination.
            fields.remove("source_url");
            fields.remove("results");
            if fields.remove("redirect_location").is_some() {
                fields.insert("redirect_omitted".into(), json!(true));
            }
            fields.insert("compacted".into(), json!(true));
            let mut copy = message.clone();
            copy["content"] = json!(result.to_string());
            Some(copy)
        }
        _ => None,
    }
}

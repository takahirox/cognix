//! A session-local view for inference. The original transcript remains the source for review.
use crate::{Error, provider::Usage};
use serde_json::{Value, json};

const RECOVERY: &str = "\nThe previous response was cut off and discarded. Continue the same task from recorded results. Return one smaller, complete, self-contained action or a short final answer. Never continue partial arguments, replay completed side effects or retry a denial. You may request fresh checks.";
const LAST_RETRY: &str = " The smaller response also exceeded a limit. Use the smallest possible step, such as a single short edit, or briefly report what remains blocked.";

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
    retries: usize,
    retry_cost: usize,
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

    pub fn budget(&self) -> String {
        format!(
            "estimated prompt usage {} tokens, {} reserved for output, {} remaining of {}",
            self.used,
            self.reserve,
            self.capacity
                .saturating_sub(self.used)
                .saturating_sub(self.reserve),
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
            let retry_only =
                self.retries > 0 && added.is_empty() && !self.compacted_since_measurement;
            if prompt > self.used && retry_only {
                // Removing the instruction must restore the measured prefix.
                self.retry_cost += prompt - self.used;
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
                // The temporary retry instruction is the newest addition.
                let mut excess = self.used - prompt;
                for cost in std::iter::once(&mut self.retry_cost).chain(added.iter_mut().rev()) {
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

    pub fn set_retries(&mut self, history: &[Value], retries: usize) {
        if retries != self.retries {
            self.retries = retries;
            let previous = message_tokens(&self.messages[0]);
            self.messages[0] = history[0].clone();
            if retries > 0 {
                let system = history[0]["content"].as_str().unwrap();
                let extra = if retries > 1 { LAST_RETRY } else { "" };
                self.messages[0]["content"] = json!(format!("{system}{RECOVERY}{extra}"));
                let added = message_tokens(&self.messages[0]) - previous;
                self.retry_cost += added;
                self.used = self.used.saturating_add(added);
            } else {
                self.used = self.used.saturating_sub(self.retry_cost);
                self.retry_cost = 0;
            }
        }
    }

    pub fn prepare(&mut self, history: &[Value], retries: usize) -> Result<bool, Error> {
        for message in &history[self.messages.len()..] {
            self.append(message, None);
        }
        self.set_retries(history, retries);
        if self.fits() {
            return Ok(false);
        }
        if self.compact_history(false) {
            return Ok(true);
        }
        Err(Error::Context(format!(
            "Local context limit after compaction: {}. Reduce --num-predict or increase --num-ctx within model capacity. Execution evidence preserved.",
            self.budget()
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

const OUTPUT_GAP: &str = "[... omitted ...]";
const ARG_GAP: &str = "[long argument omitted from history]";
pub(crate) const OMISSION_MARKERS: &[&str] = &[
    "[patch text omitted from history]", // Older transcripts.
    OUTPUT_GAP,
    ARG_GAP,
];

fn output_parts(text: &str) -> Option<(&str, &str)> {
    const SIDE: usize = 192;
    // Only shorten outputs longer than 420 characters.
    text.chars().nth(420)?;
    let head_end = text.char_indices().nth(SIDE)?.0;
    let tail_start = text.char_indices().nth_back(SIDE - 1)?.0;
    Some((&text[..head_end], &text[tail_start..]))
}

// Recognize a copied gap from older transcripts even inside a literal or
// comment. A quoted marker alone carries no evidence of a copied excerpt.
pub(crate) fn copies_output_excerpt<'a>(
    text: &str,
    before: &'a str,
    outputs: impl Iterator<Item = &'a str>,
) -> bool {
    text != before
        && text.contains(OUTPUT_GAP)
        && std::iter::once(before)
            .chain(outputs)
            .filter_map(output_parts)
            .any(|(head, tail)| {
                let excerpt = format!("{head}\n{OUTPUT_GAP}\n{tail}");
                text.matches(&excerpt).count() > before.matches(&excerpt).count()
            })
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
                    if call["function"]["name"] == "apply_patch"
                        && call["function"]["arguments"].to_string().len() > 256
                    {
                        // The paired tool result owns paths, outcomes and committed
                        // substeps. Never leave a reusable patch in shortened history.
                        call["function"]["arguments"] = json!({"compacted":true});
                        continue;
                    }
                    let Some(args) = call.pointer_mut("/function/arguments") else {
                        continue;
                    };
                    if let Some(argv) = args.get_mut("argv").and_then(Value::as_array_mut) {
                        for arg in argv {
                            if arg.as_str().is_some_and(|s| s.len() > 1024) {
                                *arg = json!(ARG_GAP);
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
            if message["tool_name"] == "read_patch_source"
                && fields
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.chars().count() > 420)
            {
                fields.remove("content");
                fields.insert("content_omitted".into(), json!(true));
            }
            if let Some((head, tail)) = fields
                .get("output")
                .and_then(Value::as_str)
                .and_then(output_parts)
            {
                // Never splice an omission marker into otherwise reusable source.
                let parts = json!({"head":head,"tail":tail});
                fields.remove("output");
                fields.insert("output_excerpt".into(), parts);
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

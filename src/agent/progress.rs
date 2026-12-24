use serde_json::Value;

pub(super) fn outstanding(events: &[Value]) -> &'static str {
    for event in events.iter().rev() {
        let result = &event["result"];
        if event["tool"] == "apply_patch" && result["executed"] == true {
            return "No command ran after the last patch. Verify the changes and complete the final response.";
        }
        if matches!(
            event["tool"].as_str(),
            Some("run_command" | "wait_command" | "stop_command")
        ) && result["executed"] == true
        {
            return "Review the recorded command results against the request and complete the final response.";
        }
    }
    "No command ran during this task. Check remaining requirements and complete the final response."
}

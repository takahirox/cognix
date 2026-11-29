//! Human-confirmed model provisioning for CLI startup.
use cognix::{
    Cancellation,
    provider::{MissingLocalModel, Ollama},
    terminal,
};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use std::{
    io::IsTerminal,
    time::{Duration, Instant},
};

const RESPONSE_LIMIT: usize = 1024 * 1024;
const LINE_LIMIT: usize = 16 * 1024;

fn report(message: &str) {
    eprintln!("cognix: {}", terminal::text(message));
}

async fn bounded_json(mut response: Response) -> Result<Value, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > RESPONSE_LIMIT {
            return Err("Ollama response exceeds 1 MiB".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "Ollama returned invalid JSON".into())
}

fn detail(value: &Value) -> String {
    value["error"]
        .as_str()
        .unwrap_or("unexpected API response")
        .chars()
        .take(500)
        .collect()
}

async fn pull(client: &Client, endpoint: &str, model: &str) -> Result<(), String> {
    let mut response = client
        .post(format!("{endpoint}/api/pull"))
        .json(&json!({"model":model,"stream":true}))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() != StatusCode::OK {
        let status = response.status();
        return Err(format!(
            "Pull HTTP {status}: {}",
            detail(&bounded_json(response).await?)
        ));
    }
    let mut line = Vec::new();
    let mut success = false;
    let mut last_output = Instant::now() - Duration::from_secs(1);
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        for byte in chunk {
            if byte != b'\n' {
                if line.len() == LINE_LIMIT {
                    return Err("Ollama pull progress line exceeds 16 KiB".into());
                }
                line.push(byte);
                continue;
            }
            let value: Value = serde_json::from_slice(&line)
                .map_err(|_| "Ollama returned invalid pull progress")?;
            line.clear();
            if value.get("error").is_some() {
                return Err(detail(&value));
            }
            let status = value["status"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Ollama returned incompatible pull progress")?;
            if success {
                return Err("Ollama sent progress after its final success response".into());
            }
            success = status == "success";
            // At most one update per second, plus the final success, without
            // accumulating the stream or printing untrusted raw responses.
            if success || last_output.elapsed() >= Duration::from_secs(1) {
                let status: String = status.chars().take(160).collect();
                if let (Some(done), Some(total)) =
                    (value["completed"].as_u64(), value["total"].as_u64())
                {
                    report(&format!("{status}: {done}/{total} bytes"));
                } else {
                    report(&status);
                }
                last_output = Instant::now();
            }
        }
    }
    if !line.is_empty() || !success {
        return Err("Ollama pull ended without a complete success response".into());
    }
    Ok(())
}

pub(super) async fn prepare(
    provider: &mut Ollama,
    require_tools: bool,
    cancel: &Cancellation,
) -> Result<(), String> {
    let Some(MissingLocalModel { tag, pull_target }) = provider
        .check_local_model(require_tools, cancel)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let endpoint = provider.endpoint();
    let role = if require_tools {
        "Working model"
    } else {
        "Reviewer model"
    };
    report(&format!(
        "{role} {tag} is missing at {endpoint}. Downloading may transfer many GB and use substantial network bandwidth and disk space."
    ));
    let recovery = format!(
        "Retry in a terminal, choose an installed model, or start Ollama and run OLLAMA_HOST='{endpoint}' ollama pull '{pull_target}'."
    );
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "Download requires interactive confirmation. {recovery}"
        ));
    }
    let seconds = std::env::var("COGNIX_DEV_PULL_TIMEOUT")
        .unwrap_or_else(|_| "3600".into())
        .parse::<u64>()
        .ok()
        .filter(|s| (1..=86400).contains(s))
        .ok_or("COGNIX_DEV_PULL_TIMEOUT must be 1–86400 seconds")?;
    let answer = terminal::submitted_input(&format!("Download {tag}? [y/N] "), cancel);
    let canceled =
        "Model provisioning canceled. You can retry when ready. Ollama may retain partial data.";
    if cancel.is_canceled() {
        return Err(canceled.into());
    }
    let answer =
        answer.map_err(|e| format!("Cannot read download confirmation: {e}. {recovery}"))?;
    if !answer.is_some_and(|a| matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes")) {
        return Err(format!(
            "Download declined or no valid confirmation received. {recovery}"
        ));
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("Cannot prepare model download: {e}. {recovery}"))?;
    report(&format!(
        "Pulling {tag} at {endpoint} (timeout {seconds}s, Ctrl-C cancels)..."
    ));
    let result = tokio::select! { biased;
        _ = cancel.wait() => return Err(canceled.into()),
        result = tokio::time::timeout(Duration::from_secs(seconds), pull(&client, endpoint, &pull_target)) => result,
    };
    result
        .map_err(|_| format!("Download timed out after {seconds}s. Increase COGNIX_DEV_PULL_TIMEOUT if needed. {recovery}"))?
        .map_err(|e| format!("Download failed: {e}. Check network access and free disk space. {recovery}"))?;
    if provider
        .check_local_model(require_tools, cancel)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err(format!(
            "Download reported success but {tag} is still missing. {recovery}"
        ));
    }
    Ok(())
}

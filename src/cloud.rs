use std::{path::PathBuf, time::Duration};
use serde_json::{json, Value};
use crate::{file_tools, credentials, evidence::EvidenceCache, metrics::Metrics, Message};

async fn tool(workspace: PathBuf, name: String, args: Value, evidence: EvidenceCache) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        evidence.execute(&workspace, &name, &args)
    }).await.map_err(|e| e.to_string())
}

// Compact outbound Groq context without altering locally retained observations.
// Source excerpts prioritize numbered lines relevant to the user's request, while
// preserving a small beginning/end sample and explicit omission markers.
fn select_evidence(content: &str, terms: &[String], budget: usize) -> String {
    if content.chars().count() <= budget { return content.to_owned(); }
    let lines: Vec<&str> = content.lines().collect();
    let mut scores: Vec<(usize, usize)> = lines.iter().enumerate().map(|(index, line)| {
        let lower = line.to_lowercase();
        let hits = terms.iter().filter(|term| lower.contains(term.as_str())).count();
        let numbered = line.split_once(": ").is_some_and(|(prefix, _)| prefix.trim().parse::<usize>().is_ok());
        (index, hits * 10 + usize::from(numbered) + usize::from(index < 3) * 8)
    }).collect();
    scores.sort_by(|a,b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut selected = std::collections::BTreeSet::new();
    let mut used = 0;
    for (index, _) in scores {
        let size = lines[index].chars().count() + 1;
        if used + size > budget.saturating_sub(100) { continue; }
        selected.insert(index);
        used += size;
    }
    let mut result = String::new();
    let mut last = None;
    for index in selected {
        if last.is_some_and(|prev| index > prev + 1) {
            result.push_str("[... omitted source lines ...]\n");
        }
        result.push_str(lines[index]);
        result.push('\n');
        last = Some(index);
    }
    result.push_str("[selected excerpts; full tool output retained in local evidence]");
    result
}

fn groq_compact_messages(messages: &[Value]) -> Vec<Value> {
    const MAX_TOOL_CHARS: usize = 1050;
    const MAX_OTHER_CHARS: usize = 2600;
    // Terms are derived from the most recent actual user request, not tool output.
    let question = messages.iter().find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str()).unwrap_or("");
    let terms: Vec<String> = question.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4).take(20).map(str::to_lowercase).collect();
    messages.iter().map(|original| {
        let mut msg = original.clone();
        let role = msg["role"].as_str().unwrap_or("");
        let limit = if role == "tool" { MAX_TOOL_CHARS } else { MAX_OTHER_CHARS };
        if let Some(content) = msg["content"].as_str() {
            if content.chars().count() > limit {
                let shortened = select_evidence(content, &terms, limit);
                msg["content"] = json!(shortened);
            }
        }
        msg
    }).collect()
}

async fn openai_compatible_chat(
    client: &reqwest::Client,
    provider_label: &str,
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
    messages: Vec<Message>,
    workspace: PathBuf,
    allow_tools: bool,
    evidence: EvidenceCache,
    metrics: Metrics,
) -> Result<String, String> {
    let mut convo: Vec<Value> = messages.into_iter().map(|m| json!({"role":m.role,"content":m.content})).collect();
    let rounds = if allow_tools { crate::investigation::tool_rounds() } else { 0 };
    for round in 0..=rounds {
        let tools_enabled = allow_tools && round < rounds;
        if allow_tools && !tools_enabled {
            convo.push(json!({"role":"user","content":crate::investigation::FINALIZE}));
        }
        let mut retries = 0;
        let outgoing = if provider_label.eq_ignore_ascii_case("groq") { groq_compact_messages(&convo) } else { convo.clone() };
        let response = loop {
            let mut req = client.post(endpoint);
            if let Some(key) = api_key {
                req = req.bearer_auth(key);
            }
            let response = req
                .json(&if tools_enabled { json!({"model":model,"messages":outgoing,"stream":false,"tools":file_tools::definitions(),"tool_choice":"auto"}) } else { json!({"model":model,"messages":outgoing,"stream":false}) })
                .send().await.map_err(|e|format!("{provider_label} connection: {e}"))?;
            if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {break response;}
            if retries >= 3 {break response;}
            let retry_header = response.headers().get("retry-after")
                .and_then(|h|h.to_str().ok())
                .and_then(|h|h.parse::<f64>().ok());
            let body = response.text().await.unwrap_or_default();
            let suggested = parse_retry_seconds(&body).or(retry_header).unwrap_or(15.0);
            let wait = suggested.ceil().clamp(1.0, 75.0) as u64;
            retries += 1;
            tokio::time::sleep(Duration::from_secs(wait)).await;
        };
        let status = response.status();
        if !status.is_success() {return Err(format!("{provider_label} HTTP {status}: {}", response.text().await.unwrap_or_default().chars().take(600).collect::<String>()));}
        let value: Value = response.json().await.map_err(|e|e.to_string())?;
        if let (Some(i),Some(o))=(value["usage"]["prompt_tokens"].as_u64(),value["usage"]["completion_tokens"].as_u64()){ metrics.tokens(&provider_label.to_ascii_lowercase(),model,i,o); }
        let msg = &value["choices"][0]["message"];
        let calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
        if calls.is_empty() {return msg["content"].as_str().map(str::to_owned).ok_or_else(||format!("{provider_label} returned no message"));}
        if !tools_enabled { return Err(format!("Unexpected {provider_label} tool call during final synthesis")); }
        convo.push(msg.clone());
        for call in calls {
            let name = call["function"]["name"].as_str().ok_or_else(|| format!("{provider_label} tool missing name"))?.to_owned();
            let args_str = call["function"]["arguments"].as_str().unwrap_or("{}");
            let args: Value = serde_json::from_str(args_str).map_err(|e|format!("{provider_label} tool arguments: {e}"))?;
            let output = tool(workspace.clone(), name, args, evidence.clone()).await?;
            convo.push(json!({"role":"tool","tool_call_id":call["id"],"content":output}));
        }
    }
    Err(format!("{provider_label} ended without a final response"))
}

pub async fn groq(client: &reqwest::Client, model: &str, messages: Vec<Message>, workspace: PathBuf, allow_tools: bool, evidence: EvidenceCache, metrics: Metrics) -> Result<String, String> {
    let key = credentials::get("groq").ok_or("Missing Groq API key. Use /apikey groq")?;
    openai_compatible_chat(
        client,
        "Groq",
        "https://api.groq.com/openai/v1/chat/completions",
        Some(&key),
        model,
        messages,
        workspace,
        allow_tools,
        evidence,
        metrics,
    ).await
}

pub async fn cellm(client: &reqwest::Client, host: &str, model: &str, messages: Vec<Message>, workspace: PathBuf, allow_tools: bool, evidence: EvidenceCache, metrics: Metrics) -> Result<String, String> {
    let endpoint = format!("{}/v1/chat/completions", host.trim_end_matches('/'));
    openai_compatible_chat(
        client,
        "CellM",
        &endpoint,
        None,
        model,
        messages,
        workspace,
        allow_tools,
        evidence,
        metrics,
    ).await
}

pub async fn gemini(client: &reqwest::Client, model: &str, messages: Vec<Message>, workspace: PathBuf, allow_tools: bool, evidence: EvidenceCache, metrics: Metrics) -> Result<String, String> {
    let key = credentials::get("gemini").ok_or("Missing Gemini API key. Use /apikey gemini")?;
    let mut context = String::new();
    let mut contents = Vec::<Value>::new();
    for message in messages {
        match message.role.as_str() {
            "system" => { context.push_str(&message.content); context.push('\n'); },
            "assistant" => contents.push(json!({"role":"model","parts":[{"text":message.content}]})),
            _ => contents.push(json!({"role":"user","parts":[{"text":message.content}]})),
        }
    }
    let defs:Vec<Value> = file_tools::definitions().iter().map(|t| {
        let f=&t["function"];
        json!({"name":f["name"],"description":f["description"],"parameters":f["parameters"]})
    }).collect();
    let rounds = if allow_tools { crate::investigation::tool_rounds() } else { 0 };
    for round in 0..=rounds {
        let tools_enabled = allow_tools && round < rounds;
        if allow_tools && !tools_enabled {
            contents.push(json!({"role":"user","parts":[{"text":crate::investigation::FINALIZE}]}));
        }
        let response = client.post(format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"))
            .header("x-goog-api-key",&key)
            .json(&if tools_enabled { json!({"systemInstruction":{"parts":[{"text":context}]},"contents":contents,"tools":[{"functionDeclarations":defs}]}) } else { json!({"systemInstruction":{"parts":[{"text":context}]},"contents":contents}) })
            .send().await.map_err(|e|format!("Gemini connection: {e}"))?;
        let status=response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(format!(
                    "Gemini model '{model}' is unavailable to this API key (404). Set GEMINI_MODEL=gemini-3.8-flash and restart DUDE. Details: {}",
                    body.chars().take(300).collect::<String>()
                ));
            }
            return Err(format!("Gemini HTTP {status}: {}",body.chars().take(600).collect::<String>()));
        }
        let value:Value=response.json().await.map_err(|e|e.to_string())?;
        if let (Some(i),Some(o))=(value["usageMetadata"]["promptTokenCount"].as_u64(),value["usageMetadata"]["candidatesTokenCount"].as_u64()){ metrics.tokens("gemini",model,i,o); }
        let candidate=&value["candidates"][0]["content"];
        let parts=candidate["parts"].as_array().ok_or_else(|| format!("Gemini no content: {}",value.to_string().chars().take(250).collect::<String>()))?;
        let calls:Vec<Value>=parts.iter().filter_map(|p|p.get("functionCall").cloned()).collect();
        if calls.is_empty() {
            let text=parts.iter().filter_map(|p|p["text"].as_str()).collect::<Vec<_>>().join("\n");
            return if text.is_empty(){Err("Gemini response has no text".into())}else{Ok(text)};
        }
        if !tools_enabled { return Err("Unexpected Gemini tool call during final synthesis".into()); }
        contents.push(candidate.clone());
        let mut responses=Vec::new();
        for call in calls {
            let name=call["name"].as_str().ok_or("Gemini tool missing name")?.to_owned();
            let args=call.get("args").cloned().unwrap_or(json!({}));
            let output=tool(workspace.clone(),name.clone(),args, evidence.clone()).await?;
            let mut reply=json!({"name":name,"response":{"output":output}});
            if let Some(id)=call.get("id"){reply["id"]=id.clone();}
            responses.push(json!({"functionResponse":reply}));
        }
        contents.push(json!({"role":"user","parts":responses}));
    }
    Err("Gemini ended without a final response".into())
}


fn parse_retry_seconds(body: &str) -> Option<f64> {
    let start = body.find("Please try again in ")? + "Please try again in ".len();
    let suffix = &body[start..];
    let end = suffix.find('s')?;
    suffix[..end].trim().parse::<f64>().ok().filter(|v|v.is_finite() && *v > 0.0)
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    #[test]
    fn groq_compaction_retains_tool_identity() {
        let messages = vec![json!({"role":"tool","tool_call_id":"call-1","content":"x".repeat(10000)})];
        let compact = groq_compact_messages(&messages);
        assert_eq!(compact[0]["tool_call_id"], "call-1");
        assert!(compact[0]["content"].as_str().unwrap().len() < 1100);
        assert_eq!(messages[0]["content"].as_str().unwrap().len(), 10000);
    }
    #[test]
    fn detects_retry_seconds() {
        assert_eq!(parse_retry_seconds("Please try again in 12.1425s."), Some(12.1425));
        assert_eq!(parse_retry_seconds("unrelated"), None);
    }
}

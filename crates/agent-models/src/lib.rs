mod codex;
pub use codex::Codex;

use agent_protocol::{ModelMetrics, TokenUsage};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
pub struct ModelResponse {
    pub output: Result<Vec<Value>>,
    pub metrics: ModelMetrics,
}
pub struct DecisionResponse {
    pub output: Result<Value>,
    pub metrics: ModelMetrics,
}

pub const BASE_URL: &str = "https://api.subq.ai/v1";
pub const DEFAULT_MODEL: &str = "subq-savant-1.4";
const REASONING_EFFORT: &str = "medium";
const SUBQ_OUTPUT_BUDGET: u32 = 65_536;

pub const DECISION_MODEL: &str = "subq-snap-1.2";

pub fn current_model(model: &str) -> &str {
    match model {
        "subq-preview" | "subq-1p2-medium" => DEFAULT_MODEL,
        model => model,
    }
}

pub struct ModelRequest<'a> {
    pub model: &'a str,
    pub instructions: &'a str,
    pub input: &'a [Value],
    pub tools: Vec<Value>,
    pub review: bool,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn supports_review(&self) -> bool {
        false
    }
    async fn decide(
        &self,
        _state: Value,
        _questions: Value,
        _cancel: &CancellationToken,
    ) -> DecisionResponse {
        DecisionResponse {
            output: Err(anyhow::anyhow!("Context selection unavailable")),
            metrics: ModelMetrics::default(),
        }
    }
    async fn respond(
        &self,
        request: ModelRequest<'_>,
        cancel: &CancellationToken,
        deltas: mpsc::Sender<String>,
    ) -> ModelResponse;
}
pub struct Subquadratic {
    client: reqwest::Client,
    key: String,
    base_url: String,
}
impl Subquadratic {
    pub fn new(key: String) -> Result<Self> {
        // The override is a process-level developer/testing option, never renderer-controlled.
        let base_url = std::env::var("SUBSTRATE_API_BASE").unwrap_or_else(|_| BASE_URL.into());
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(20))
                .timeout(std::time::Duration::from_secs(600))
                .build()?,
            key,
            base_url,
        })
    }
    pub async fn models(&self) -> Result<Value> {
        ensure!(
            !self.key.is_empty(),
            "Add your Subquadratic API key in Settings"
        );
        let response = self
            .client
            .get(format!("{}/models", self.base_url))
            .bearer_auth(&self.key)
            .send()
            .await?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "Subquadratic model listing failed (HTTP {status})"
        );
        let result: Value = response.json().await?;
        Ok(result["data"].clone())
    }
}
pub fn parse_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input_tokens: usage["prompt_tokens"]
            .as_u64()
            .or_else(|| usage["input_tokens"].as_u64()),
        output_tokens: usage["completion_tokens"]
            .as_u64()
            .or_else(|| usage["output_tokens"].as_u64()),
        total_tokens: usage["total_tokens"].as_u64(),
        cached_tokens: usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| usage["input_tokens_details"]["cached_tokens"].as_u64()),
        reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .or_else(|| usage["output_tokens_details"]["reasoning_tokens"].as_u64()),
    }
}
const SSE_FRAME_LIMIT: usize = 8 * 1024 * 1024;
// Parses an event stream by line, accepting CRLF, LF or CR line endings as the
// HTML event-stream grammar does, and dispatches an event on each blank line.
// Buffer bytes, not lossy UTF-8 chunks: network packets may split Unicode characters.
#[derive(Default)]
struct Sse {
    bytes: Vec<u8>,
    // Data lines of the event being assembled.
    data: Vec<String>,
    data_len: usize,
    // The previous chunk ended in CR, so a leading LF completes that CRLF.
    after_cr: bool,
}
impl Sse {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Value>> {
        let mut chunk = chunk;
        if self.after_cr && !chunk.is_empty() {
            self.after_cr = false;
            if chunk[0] == b'\n' {
                chunk = &chunk[1..];
            }
        }
        self.bytes.extend_from_slice(chunk);
        let mut out = vec![];
        let mut start = 0;
        while let Some(offset) = self.bytes[start..]
            .iter()
            .position(|b| *b == b'\n' || *b == b'\r')
        {
            let end = start + offset;
            let mut next = end + 1;
            if self.bytes[end] == b'\r' {
                match self.bytes.get(next) {
                    Some(b'\n') => next += 1,
                    Some(_) => {}
                    None => self.after_cr = true,
                }
            }
            let line = std::str::from_utf8(&self.bytes[start..end])?.to_owned();
            start = next;
            if let Some(event) = self.line(&line)? {
                out.push(event);
            }
        }
        self.bytes.drain(..start);
        ensure!(
            self.bytes.len() + self.data_len < SSE_FRAME_LIMIT,
            "SSE frame too large"
        );
        Ok(out)
    }
    fn line(&mut self, line: &str) -> Result<Option<Value>> {
        if line.is_empty() {
            let data = std::mem::take(&mut self.data).join("\n");
            self.data_len = 0;
            return Ok(if data == "[DONE]" {
                Some(json!({"done":true}))
            } else if data.is_empty() {
                None
            } else {
                Some(serde_json::from_str(&data)?)
            });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        if field == "data" {
            let value = value.strip_prefix(' ').unwrap_or(value);
            self.data_len += value.len() + 1;
            ensure!(self.data_len < SSE_FRAME_LIMIT, "SSE frame too large");
            self.data.push(value.to_owned());
        }
        Ok(None)
    }
}
// The harness owns history locally. Translate its provider-neutral items into the
// documented stateless Chat Completions contract (Responses requires server-side IDs).
fn chat_messages(instructions: &str, input: &[Value]) -> Vec<Value> {
    let mut messages = vec![json!({"role":"system","content":instructions})];
    let mut assistant: Option<Value> = None;
    for item in input {
        match item["type"].as_str().unwrap_or("") {
            "message" => {
                if let Some(a) = assistant.take() {
                    messages.push(a);
                }
                let text = item["content"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                assistant = Some(json!({"role":"assistant","content":text}));
            }
            "function_call" => {
                let a = assistant.get_or_insert_with(|| json!({"role":"assistant","content":null}));
                if a.get("tool_calls").is_none() {
                    a["tool_calls"] = json!([]);
                }
                a["tool_calls"].as_array_mut().unwrap().push(json!({"id":item["call_id"],"type":"function","function":{"name":item["name"],"arguments":item["arguments"]}}));
            }
            "function_call_output" => {
                if let Some(a) = assistant.take() {
                    messages.push(a);
                }
                messages.push(
                    json!({"role":"tool","tool_call_id":item["call_id"],"content":item["output"]}),
                );
            }
            _ => {
                if let Some(a) = assistant.take() {
                    messages.push(a);
                }
                messages.push(item.clone());
            }
        }
    }
    if let Some(a) = assistant {
        messages.push(a);
    }
    messages
}
#[async_trait]
impl ModelProvider for Subquadratic {
    fn supports_review(&self) -> bool {
        true
    }
    async fn decide(
        &self,
        state: Value,
        questions: Value,
        cancel: &CancellationToken,
    ) -> DecisionResponse {
        let start = Instant::now();
        let mut metrics = ModelMetrics::default();
        let output = self.decisions(state, questions, cancel, &mut metrics).await;
        metrics.duration_ms = Some(start.elapsed().as_millis() as u64);
        DecisionResponse { output, metrics }
    }
    async fn respond(
        &self,
        request: ModelRequest<'_>,
        cancel: &CancellationToken,
        deltas: mpsc::Sender<String>,
    ) -> ModelResponse {
        let start = Instant::now();
        let mut metrics = ModelMetrics::default();
        let review = request.review;
        let stream = self.stream(request, cancel, deltas, &mut metrics, start);
        let output = if review {
            match tokio::time::timeout(std::time::Duration::from_secs(90), stream).await {
                Ok(output) => output,
                Err(_) => Err(anyhow::anyhow!("SubQ review timed out")),
            }
        } else {
            stream.await
        };
        metrics.duration_ms = Some(start.elapsed().as_millis() as u64);
        ModelResponse { output, metrics }
    }
}
impl Subquadratic {
    async fn decisions(
        &self,
        state: Value,
        questions: Value,
        cancel: &CancellationToken,
        metrics: &mut ModelMetrics,
    ) -> Result<Value> {
        ensure!(!cancel.is_cancelled(), "Interrupted");
        ensure!(!self.key.is_empty(), "Missing Subquadratic API key");
        ensure!(
            questions
                .as_object()
                .is_some_and(|q| (1..=128).contains(&q.len())),
            "Invalid Snap question count"
        );
        let payload = serde_json::to_vec(
            &json!({"model":DECISION_MODEL,"state":state,"questions":questions}),
        )?;
        ensure!(
            payload.len() <= 512 * 1024,
            "Snap selection request exceeds byte limit"
        );
        metrics.request_bytes = Some(payload.len() as u64);
        let request = self
            .client
            .post(format!("{}/systemone", self.base_url))
            .bearer_auth(&self.key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(std::time::Duration::from_secs(30))
            .body(payload)
            .send();
        let response = tokio::select! {
            _=cancel.cancelled()=>bail!("Interrupted"),
            response=request=>response.map_err(|_| anyhow::anyhow!("Could not reach Snap"))?
        };
        metrics.http_status = Some(response.status().as_u16());
        ensure!(
            response.status().is_success(),
            "Snap returned HTTP {}",
            response.status().as_u16()
        );
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) =
            tokio::select! { _=cancel.cancelled()=>bail!("Interrupted"), c=stream.next()=>c }
        {
            let chunk = chunk.map_err(|_| anyhow::anyhow!("Snap response interrupted"))?;
            metrics.response_bytes = Some(metrics.response_bytes.unwrap_or(0) + chunk.len() as u64);
            ensure!(
                bytes.len() + chunk.len() <= 1024 * 1024,
                "Snap response exceeds byte limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let response: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid Snap JSON response"))?;
        if response["usage"].is_object() {
            metrics.usage = Some(parse_usage(&response["usage"]));
        }
        ensure!(response["answers"].is_object(), "Missing Snap answers");
        Ok(response["answers"].clone())
    }
    async fn stream(
        &self,
        request: ModelRequest<'_>,
        cancel: &CancellationToken,
        deltas: mpsc::Sender<String>,
        metrics: &mut ModelMetrics,
        start: Instant,
    ) -> Result<Vec<Value>> {
        ensure!(
            !self.key.is_empty(),
            "Add your Subquadratic API key in Settings"
        );
        let ModelRequest {
            model,
            instructions,
            input,
            tools,
            review,
        } = request;
        let tools: Vec<_> = tools
            .into_iter()
            .map(|mut t| {
                t.as_object_mut().unwrap().remove("type");
                json!({"type":"function","function":t})
            })
            .collect();
        let effort = if review { "max" } else { REASONING_EFFORT };
        metrics.reasoning_effort = Some(effort.into());
        let payload = serde_json::to_vec(
            &json!({"model":model,"messages":chat_messages(instructions,input),"tools":tools,"stream":true,"store":false,"max_tokens":SUBQ_OUTPUT_BUDGET,"reasoning_effort":effort}),
        )?;
        metrics.request_bytes = Some(payload.len() as u64);
        let request = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&self.key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .send();
        let response = tokio::select! {_=cancel.cancelled()=>bail!("Interrupted"),r=request=>r.context("Could not reach Subquadratic")?};
        let status = response.status();
        metrics.http_status = Some(status.as_u16());
        if !status.is_success() {
            bail!(
                "Subquadratic returned HTTP {}. {}",
                status.as_u16(),
                match status.as_u16() {
                    401 => "Check your API key.",
                    403 => "SubQ Savant requires early-access permission for your organization.",
                    429 => "Rate limit or quota reached; try again later.",
                    _ => "Check provider availability and your model configuration.",
                }
            );
        }
        let mut stream = response.bytes_stream();
        let mut parser = Sse::default();
        let mut calls = std::collections::BTreeMap::<u64, (String, String, String)>::new();
        let mut text = String::new();
        let mut finished = false;
        let mut done = false;
        loop {
            let next =
                tokio::select! {_=cancel.cancelled()=>bail!("Interrupted"),n=stream.next()=>n};
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk?;
            metrics.response_bytes = Some(metrics.response_bytes.unwrap_or(0) + chunk.len() as u64);
            for event in parser.push(&chunk)? {
                if event["usage"].is_object() {
                    metrics.usage = Some(parse_usage(&event["usage"]));
                }
                if event["done"] == true {
                    ensure!(finished, "Provider stream ended before a finish reason");
                    done = true;
                    break;
                }
                ensure!(
                    event.get("error").is_none_or(Value::is_null),
                    "Subquadratic stream returned an error"
                );
                let choice = &event["choices"][0];
                let delta = &choice["delta"];
                if metrics.first_output_ms.is_none()
                    && (delta["content"].as_str().is_some_and(|s| !s.is_empty())
                        || delta["tool_calls"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty()))
                {
                    metrics.first_output_ms = Some(start.elapsed().as_millis() as u64);
                }
                if let Some(part) = delta["content"].as_str() {
                    text.push_str(part);
                    let _ = deltas.send(part.into()).await;
                }
                if let Some(parts) = delta["tool_calls"].as_array() {
                    for part in parts {
                        let index = part["index"].as_u64().context("Missing tool call index")?;
                        ensure!(index < 64, "Too many tool calls");
                        let entry = calls.entry(index).or_default();
                        if let Some(id) = part["id"].as_str() {
                            entry.0.push_str(id);
                        }
                        if let Some(name) = part["function"]["name"].as_str() {
                            entry.1.push_str(name);
                        }
                        if let Some(args) = part["function"]["arguments"].as_str() {
                            entry.2.push_str(args);
                        }
                        ensure!(entry.2.len() < 1024 * 1024, "Tool arguments exceed limit");
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    // Read the trailer even for length/content-filter stops: it may
                    // contain the only provider usage report for this failed call.
                    metrics.finish_reason = Some(reason.into());
                    finished = true;
                }
            }
            if done {
                break;
            }
        }
        ensure!(finished, "Provider stream ended unexpectedly");
        let reason = metrics.finish_reason.as_deref().unwrap_or("unknown");
        ensure!(
            matches!(reason, "stop" | "tool_calls"),
            "Model stopped with {reason}; output may have reached its token limit"
        );
        let mut out = vec![];
        if !text.is_empty() {
            out.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}));
        }
        for (_, (id, name, args)) in calls {
            ensure!(!id.is_empty() && !name.is_empty(), "Incomplete tool call");
            out.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":args}));
        }
        ensure!(
            !out.is_empty(),
            "Model returned an empty response; its output budget may have been spent on reasoning"
        );
        Ok(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_unicode_and_crlf() {
        let mut s = Sse::default();
        let bytes = "data: {\"delta\":\"世界\"}\r\n\r\n".as_bytes();
        let mut out = vec![];
        for b in bytes {
            out.extend(s.push(&[*b]).unwrap());
        }
        assert_eq!(out[0]["delta"], "世界");
    }
    #[test]
    fn mixed_line_endings_in_one_event() {
        let mut s = Sse::default();
        let events = s
            .push(b"data: {\"a\":1}\n\r\ndata: {\"b\":2}\r\n\ndata: [DONE]\r\r")
            .unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["a"], 1);
        assert_eq!(events[1]["b"], 2);
        assert_eq!(events[2]["done"], true);
    }
    #[test]
    fn cr_only_lines_and_multi_line_data() {
        let mut s = Sse::default();
        let events = s
            .push(b": comment\revent: delta\rdata: {\"x\":\rdata: 1}\r\r")
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["x"], 1);
    }
    #[test]
    fn crlf_split_across_network_chunks() {
        let mut s = Sse::default();
        // CR ends one chunk and its LF starts the next: still one line ending.
        assert!(s.push(b"data: {\"n\":1}\r").unwrap().is_empty());
        // The next CR is the blank line that dispatches the event.
        let events = s.push(b"\n\r").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["n"], 1);
        // Its LF arrives next and must not count as a second blank line.
        let events = s.push(b"\ndata: {\"n\":2}\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["n"], 2);
    }
    #[test]
    fn every_byte_split_with_mixed_endings() {
        let bytes = "data: {\"d\":\"é世\"}\n\r\ndata: {\"d\":2}\r\rdata: [DONE]\r\n\n".as_bytes();
        let mut s = Sse::default();
        let mut out = vec![];
        for b in bytes {
            out.extend(s.push(&[*b]).unwrap());
        }
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["d"], "é世");
        assert_eq!(out[1]["d"], 2);
        assert_eq!(out[2]["done"], true);
    }
    #[test]
    fn rejects_oversized_frames() {
        let mut s = Sse::default();
        s.push(b"data: ").unwrap();
        let big = vec![b'x'; SSE_FRAME_LIMIT];
        assert!(s.push(&big).is_err());
        let mut s = Sse::default();
        let line = vec![b'y'; 1024 * 1024];
        let mut failed = false;
        for _ in 0..9 {
            let mut chunk = b"data: ".to_vec();
            chunk.extend_from_slice(&line);
            chunk.push(b'\n');
            if s.push(&chunk).is_err() {
                failed = true;
                break;
            }
        }
        assert!(
            failed,
            "data accumulated across lines must count toward the limit"
        );
    }
    #[test]
    fn multiple_events() {
        let mut s = Sse::default();
        assert_eq!(
            s.push(b"data: {}\n\ndata: {}\n\ndata: [DONE]\n\n")
                .unwrap()
                .len(),
            3
        );
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    #[test]
    fn preserves_zero_and_missing_provider_fields() {
        let usage = parse_usage(
            &json!({"prompt_tokens":123,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":0}}),
        );
        assert_eq!(usage.input_tokens, Some(123));
        assert_eq!(usage.output_tokens, Some(0));
        assert_eq!(usage.cached_tokens, Some(0));
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.total_tokens, None);
        assert!(parse_usage(&json!({})).input_tokens.is_none());
    }
    #[test]
    fn accepts_usage_only_events_after_finish_and_mixed_framing() {
        let mut parser = Sse::default();
        let events=parser.push(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\r\n\r\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":4}}\n\ndata: [DONE]\n\n").unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(parse_usage(&events[1]["usage"]).input_tokens, Some(4));
        assert_eq!(events[2]["done"], true);
    }
}

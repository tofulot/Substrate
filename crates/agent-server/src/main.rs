use agent_protocol::{Request, failure, success};
use agent_runtime::{Job, Runtime};
use agent_storage::Storage;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc, watch},
};
use tokio_util::sync::CancellationToken;

const DEFAULT_MAX_STEPS: u64 = 64;
const MAX_MAX_STEPS: u64 = 128;

struct Config {
    key: String,
    search_key: String,
    model: String,
    max_steps: usize,
    context_budget_bytes: usize,
}
#[derive(Clone)]
struct Server {
    storage: Storage,
    runtime: Runtime,
    config: Arc<Mutex<Config>>,
    config_path: PathBuf,
}
/// A saved snapshot whose workspace can no longer be compared, for example
/// because the folder was renamed or removed.
fn unavailable_context(snapshot: Value, error: &anyhow::Error) -> Value {
    json!({
        "snapshot": snapshot,
        "stale": false,
        "freshness": "unavailable",
        "unavailable_reason": agent_context::bounded(&format!("{error:#}"), 512),
        "changed_paths": [],
        "checked_at": agent_context::now_ms(),
    })
}
/// Replace the settings file atomically: write a sibling temporary file,
/// flush it to disk, then rename it over the old one. Readers see either the
/// old or the new settings, never a partial file.
async fn write_config(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let name = path
        .file_name()
        .context("Settings path has no file name")?
        .to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let result = async {
        let mut file = tokio::fs::File::create(&temp).await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    Ok(result?)
}
fn str_arg<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
    agent_tools::string(p, k)
}
impl Server {
    async fn root(&self, p: &Value) -> Result<PathBuf> {
        let s = self.storage.get(str_arg(p, "session_id")?).await?;
        agent_tools::workspace(&s.project)
    }
    async fn dispatch(&self, r: &Request) -> Result<Value> {
        let p = &r.params;
        match r.method.as_str() {
            "ping" => Ok(json!({"version":env!("CARGO_PKG_VERSION"),"provider":"subquadratic"})),
            "config.get" => {
                let c = self.config.lock().await;
                Ok(
                    json!({"model":c.model,"has_key":!c.key.is_empty(),"has_search_key":!c.search_key.is_empty(),"max_steps":c.max_steps,"context_budget_bytes":c.context_budget_bytes}),
                )
            }
            "config.credentials" => {
                let key = str_arg(p, "key")?;
                ensure!(key.len() < 8192, "Invalid API key");
                self.config.lock().await.key = key.into();
                Ok(json!(true))
            }
            "config.web_search_credentials" => {
                let key = str_arg(p, "key")?.trim();
                ensure!(
                    key.len() < 8192 && key.bytes().all(|byte| byte.is_ascii_graphic()),
                    "Invalid Brave Search API key"
                );
                self.config.lock().await.search_key = key.into();
                Ok(json!(true))
            }
            "config.update" => {
                let model = agent_models::current_model(str_arg(p, "model")?);
                ensure!(
                    model.starts_with("subq-") && !model.contains("snap") && model.len() < 120,
                    "Select a SubQ generative model; Snap uses a separate Decisions API"
                );
                let mut c = self.config.lock().await;
                let max_steps = p["max_steps"]
                    .as_u64()
                    .unwrap_or(c.max_steps as u64)
                    .clamp(1, MAX_MAX_STEPS) as usize;
                let budget = p["context_budget_bytes"]
                    .as_u64()
                    .unwrap_or(c.context_budget_bytes as u64) as usize;
                ensure!(
                    (32 * 1024..=4 * 1024 * 1024).contains(&budget),
                    "Repository context budget must be 32 KiB–4 MiB"
                );
                // Persist first; the live settings change only once the file
                // holds them, so a failed save leaves both as they were.
                write_config(
                    &self.config_path,
                    &serde_json::to_vec(
                        &json!({"model":model,"max_steps":max_steps,"context_budget_bytes":budget}),
                    )?,
                )
                .await
                .context("Saving settings")?;
                c.context_budget_bytes = budget;
                c.model = model.into();
                c.max_steps = max_steps;
                Ok(json!(true))
            }
            "models.list" => {
                // A candidate key is tested as given and never stored here.
                let key = match p["key"].as_str().map(str::trim) {
                    Some(candidate) if !candidate.is_empty() => {
                        ensure!(candidate.len() < 8192, "Invalid API key");
                        candidate.to_owned()
                    }
                    _ => self.config.lock().await.key.clone(),
                };
                agent_models_list(key).await
            }
            "project.open" => {
                let root = agent_tools::workspace(str_arg(p, "path")?)?;
                let branch = agent_tools::git(&root, &["branch", "--show-current"])
                    .await
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                Ok(
                    json!({"path":root.to_string_lossy(),"name":root.file_name().unwrap_or_default().to_string_lossy(),"branch":branch}),
                )
            }
            "session.create" => {
                let root = agent_tools::workspace(str_arg(p, "project")?)?;
                let session = self.storage.create(root.to_string_lossy().into()).await?;
                let budget = self.config.lock().await.context_budget_bytes;
                agent_core::capture_context(
                    &session,
                    &self.storage,
                    budget,
                    &CancellationToken::new(),
                )
                .await?;
                Ok(serde_json::to_value(session)?)
            }
            "context.refresh" => {
                let jobs = self.runtime.jobs.lock().await;
                ensure!(
                    jobs.is_empty(),
                    "Context refreshes automatically between model turns while an agent runs"
                );
                let session = self.storage.get(str_arg(p, "session_id")?).await?;
                let budget = self.config.lock().await.context_budget_bytes;
                let packet = agent_core::capture_context(
                    &session,
                    &self.storage,
                    budget,
                    &CancellationToken::new(),
                )
                .await?;
                drop(jobs);
                self.runtime.emit("context.updated",json!({"session_id":session.id,"snapshot_id":packet.manifest.id,"revision":packet.manifest.revision})).await;
                Ok(serde_json::to_value(packet.manifest)?)
            }
            "context.get" => {
                let session = self.storage.get(str_arg(p, "session_id")?).await?;
                let snapshot = self
                    .storage
                    .context(&session.id, p["snapshot_id"].as_str())
                    .await?;
                let Some(snapshot) = snapshot else {
                    return Ok(
                        json!({"snapshot":null,"stale":false,"freshness":"current","changed_paths":[],"checked_at":agent_context::now_ms()}),
                    );
                };
                // A moved or deleted workspace still has its saved snapshot;
                // only the freshness comparison is unavailable.
                let root = match agent_tools::workspace(&session.project) {
                    Ok(root) => root,
                    Err(error) => {
                        return Ok(unavailable_context(
                            serde_json::to_value(&snapshot)?,
                            &error,
                        ));
                    }
                };
                let head = agent_tools::git(&root, &["rev-parse", "HEAD"])
                    .await
                    .ok()
                    .map(|s| s.trim().to_string());
                let prior = snapshot.clone();
                let budget = self.config.lock().await.context_budget_bytes;
                let session_id = session.id.clone();
                let task = agent_core::selection_task(&session);
                let current = tokio::task::spawn_blocking(move || {
                    agent_context::scan(
                        &root,
                        &session_id,
                        budget,
                        Some(&prior),
                        head,
                        &CancellationToken::new(),
                        &task,
                    )
                })
                .await?;
                let current = match current {
                    Ok(current) => current,
                    Err(error) => {
                        return Ok(unavailable_context(
                            serde_json::to_value(&snapshot)?,
                            &error,
                        ));
                    }
                };
                let stale = current.manifest.digest != snapshot.digest;
                Ok(
                    json!({"snapshot":snapshot,"stale":stale,"freshness":if stale {"stale"} else {"current"},"changed_paths":if stale{current.manifest.changes.iter().map(|c|c.path.clone()).collect::<Vec<_>>()}else{vec![]},"checked_at":agent_context::now_ms()}),
                )
            }
            "context.history" => Ok(json!(
                self.storage
                    .context_history(str_arg(p, "session_id")?)
                    .await?
            )),
            "context.file" => Ok(
                json!({"content":self.storage.context_file(str_arg(p,"session_id")?,str_arg(p,"snapshot_id")?,str_arg(p,"path")?).await?}),
            ),
            "usage.get" => {
                let session = self.storage.get(str_arg(p, "session_id")?).await?;
                self.storage.usage(&session.id).await
            }
            "session.list" => Ok(serde_json::to_value(self.storage.list().await?)?),
            "session.resume" => {
                // Read in this order so that every event a client must replay
                // has a seq above event_seq: saved messages, then the event
                // log, then whether the job is still running.
                let session = self.storage.get(str_arg(p, "session_id")?).await?;
                let live = self.runtime.live_state(&session.id).await;
                let jobs = self.runtime.jobs.lock().await;
                let job = jobs.get(&session.id);
                let streamed = live.message.filter(|(id, _)| {
                    job.is_some() && !session.messages.iter().any(|message| &message.id == id)
                });
                let mut result = serde_json::to_value(session)?;
                if let Some(messages) = result["messages"].as_array_mut() {
                    for message in messages {
                        if let Some(tool) = message.get_mut("tool") {
                            compact_tool(tool);
                        }
                    }
                }
                // Text already streamed in the current turn, not yet saved.
                if let Some((id, content)) = streamed
                    && let Some(messages) = result["messages"].as_array_mut()
                {
                    messages.push(json!({"id":id,"role":"assistant","content":content}));
                }
                result["running"] = json!(job.is_some());
                result["event_seq"] = json!(live.seq);
                if let Some(job) = job {
                    result["approval_mode"] = json!(*job.approval_mode.borrow());
                }
                Ok(result)
            }
            // Full detail for one tool card, which session.resume may compact.
            "session.tool" => {
                let session = self.storage.get(str_arg(p, "session_id")?).await?;
                let tool_id = str_arg(p, "tool_id")?;
                let tool = session
                    .messages
                    .into_iter()
                    .filter_map(|message| message.tool)
                    .find(|tool| tool.id == tool_id)
                    .context("Tool activity not found")?;
                Ok(serde_json::to_value(tool)?)
            }
            "agent.start" => {
                let sid = str_arg(p, "session_id")?.to_owned();
                let task = str_arg(p, "task")?.to_owned();
                ensure!(
                    !task.trim().is_empty() && task.len() <= 64000,
                    "Task must contain 1–64000 bytes"
                );
                let mut jobs = self.runtime.jobs.lock().await;
                ensure!(
                    !jobs.contains_key(&sid),
                    "This conversation is already running"
                );
                let session = self.storage.get(&sid).await?;
                ensure!(!jobs.keys().any(|other| other == &sid), "Session busy");
                // One running agent in this foundation release prevents overlapping workspace edits.
                ensure!(
                    jobs.is_empty(),
                    "Another agent is running. Stop it before starting a new task."
                );
                let c = self.config.lock().await;
                let selection_mode = match p.get("context_selection") {
                    None => agent_core::SelectionMode::Auto,
                    Some(mode) if mode == "auto" => agent_core::SelectionMode::Auto,
                    Some(mode) if mode == "snap" => agent_core::SelectionMode::Snap,
                    Some(mode) if mode == "local" => agent_core::SelectionMode::Local,
                    _ => anyhow::bail!("context_selection must be auto, local, or snap"),
                };
                let snippet_packing = match p.get("context_packing") {
                    None => true,
                    Some(mode) if mode == "snippets" => true,
                    Some(mode) if mode == "whole_files" => false,
                    _ => anyhow::bail!("context_packing must be snippets or whole_files"),
                };
                let subq_review = p.get("subq_review").map_or(Ok(true), |value| {
                    value.as_bool().context("subq_review must be a boolean")
                })?;
                let approval_mode = p
                    .get("approval_mode")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                let required_checks: Vec<String> = p
                    .get("required_checks")
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or_default();
                ensure!(
                    required_checks.len() <= 16
                        && required_checks
                            .iter()
                            .all(|check| !check.trim().is_empty() && check.len() <= 8192),
                    "Provide at most 16 nonempty required check commands"
                );
                let (approval_mode, _) = watch::channel(approval_mode);
                let isolated_checks = match p.get("check_mode") {
                    None => None,
                    Some(mode) if mode == "approved" => None,
                    Some(mode) if mode == "isolated" => {
                        Some(agent_tools::IsolatedChecks::from_environment()?)
                    }
                    _ => anyhow::bail!("check_mode must be approved or isolated"),
                };
                let (model, provider): (String, Box<dyn agent_models::ModelProvider>) =
                    if let Some(model) = p.get("eval_codex_model") {
                        let model = model.as_str().context("Invalid Codex eval model")?;
                        ensure!(
                            model.starts_with("gpt-")
                                && model.len() < 120
                                && model
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
                            "Invalid Codex eval model"
                        );
                        let executable = std::env::var_os("SUBSTRATE_EVAL_CODEX")
                            .context("Codex eval is disabled for this server")?;
                        let selector = if c.key.is_empty() {
                            ensure!(
                                selection_mode == agent_core::SelectionMode::Local,
                                "Use local selection when evaluating Codex without a SubQ key"
                            );
                            None
                        } else {
                            Some(agent_models::Subquadratic::new(c.key.clone())?)
                        };
                        (
                            model.into(),
                            Box::new(agent_models::Codex::new(executable.into(), selector)?),
                        )
                    } else {
                        ensure!(
                            !c.key.is_empty(),
                            "Add your Subquadratic API key in Settings"
                        );
                        (
                            c.model.clone(),
                            Box::new(agent_models::Subquadratic::new(c.key.clone())?),
                        )
                    };
                let config = agent_core::RunConfig {
                    web: agent_tools::WebTools::new(&c.search_key)?,
                    selection_mode,
                    snippet_packing,
                    subq_review,
                    required_checks,
                    isolated_checks,
                    approval_mode: approval_mode.clone(),
                    model,
                    max_steps: c.max_steps,
                    context_budget_bytes: c.context_budget_bytes,
                };
                drop(c);
                let token = CancellationToken::new();
                jobs.insert(
                    sid.clone(),
                    Job {
                        cancel: token.clone(),
                        approval_mode,
                    },
                );
                drop(jobs);
                let server = self.clone();
                tokio::spawn(async move {
                    let result = agent_core::run(
                        session,
                        task,
                        config,
                        server.storage.clone(),
                        server.runtime.clone(),
                        token.clone(),
                        provider,
                    )
                    .await;
                    server.runtime.jobs.lock().await.remove(&sid);
                    let (method, message) = match result {
                        Ok(_) => ("agent.completed", None),
                        Err(e) if token.is_cancelled() => {
                            ("agent.interrupted", Some(e.to_string()))
                        }
                        Err(e) => ("agent.failed", Some(e.to_string())),
                    };
                    server
                        .runtime
                        .emit(method, json!({"session_id":sid,"message":message}))
                        .await;
                });
                Ok(json!({"started":true}))
            }
            "agent.set_approval_mode" => {
                let sid = str_arg(p, "session_id")?;
                let mode = serde_json::from_value(p["approval_mode"].clone())?;
                if let Some(job) = self.runtime.jobs.lock().await.get(sid) {
                    job.approval_mode.send_replace(mode);
                }
                Ok(json!(true))
            }
            "agent.interrupt" | "session.cancel" => {
                if let Some(job) = self
                    .runtime
                    .jobs
                    .lock()
                    .await
                    .get(str_arg(p, "session_id")?)
                {
                    job.cancel.cancel();
                }
                Ok(json!(true))
            }
            "tool.approve" | "tool.reject" => {
                self.runtime
                    .resolve(
                        str_arg(p, "session_id")?,
                        str_arg(p, "tool_id")?,
                        r.method == "tool.approve",
                    )
                    .await?;
                Ok(json!(true))
            }
            "files.list" => {
                agent_tools::entries(
                    &self.root(p).await?,
                    p["path"].as_str().unwrap_or(""),
                    p["offset"].as_u64().unwrap_or(0) as usize,
                )
                .await
            }
            "files.read" => Ok(
                json!({"content":agent_tools::read(&self.root(p).await?,str_arg(p,"path")?).await?}),
            ),
            "git.branch" => Ok(json!(
                agent_tools::git(&self.root(p).await?, &["branch", "--show-current"])
                    .await
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            )),
            "git.status" => agent_tools::changes(&self.root(p).await?).await,
            "git.file" => {
                agent_tools::changed_file(
                    &self.root(p).await?,
                    str_arg(p, "path")?,
                    p["original_path"].as_str(),
                )
                .await
            }
            _ => anyhow::bail!("Unknown method: {}", r.method),
        }
    }
}
/// Tool output kept inline when a conversation is reopened.
const RESUME_OUTPUT_BYTES: usize = 16 * 1024;
/// Largest reply the harness writes. The desktop rejects frames over 8 MiB,
/// so anything bigger becomes an ordinary error instead of a disconnect.
const MAX_RESPONSE_BYTES: usize = 7 * 1024 * 1024;
/// Keep a reopened conversation small: completed tool cards keep a bounded
/// output excerpt and short arguments, and fetch the rest with session.tool.
/// Pending approvals keep everything so they can still be reviewed.
fn compact_tool(tool: &mut Value) {
    if tool["status"] == "approval" {
        return;
    }
    let mut omitted = false;
    if let Some(output) = tool["output"].as_str()
        && output.len() > RESUME_OUTPUT_BYTES
    {
        let mut end = RESUME_OUTPUT_BYTES;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        tool["output"] = json!(&output[..end]);
        omitted = true;
    }
    if let Some(object) = tool.as_object_mut()
        && object.remove("preview").is_some()
    {
        object.insert("has_preview".into(), json!(true));
        omitted = true;
    }
    if let Some(arguments) = tool["arguments"].as_object_mut() {
        for value in arguments.values_mut() {
            if value.as_str().is_some_and(|text| text.len() > 1024) {
                *value = json!("[omitted]");
                omitted = true;
            }
        }
    }
    if omitted {
        tool["details_omitted"] = json!(true);
    }
}
fn reply(id: Value, result: Result<Value>) -> Value {
    let value = match result {
        Ok(result) => success(id.clone(), result),
        Err(e) => return failure(id, -32000, &e.to_string()),
    };
    let size = serde_json::to_vec(&value).map_or(usize::MAX, |bytes| bytes.len());
    if size > MAX_RESPONSE_BYTES {
        return failure(
            id,
            -32001,
            &format!(
                "Response too large to send ({:.1} MiB). Open the items individually.",
                size as f64 / (1024.0 * 1024.0)
            ),
        );
    }
    value
}
async fn agent_models_list(key: String) -> Result<Value> {
    agent_models::Subquadratic::new(key)?.models().await
}
#[tokio::main]
async fn main() -> Result<()> {
    let db = std::env::var_os("SUBSTRATE_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".substrate/sessions.db")
        });
    // Hold the database for this process's lifetime before recovery rewrites
    // jobs that another live harness may still be running.
    let _database_lock = agent_storage::lock_database(&db, std::time::Duration::from_secs(3))
        .await
        .context("Locking session database")?;
    let storage = Storage::open(&db)
        .await
        .context("Opening session database")?;
    storage.recover_interrupted().await?;
    let config_path = db.with_file_name("config.json");
    let saved: Value = tokio::fs::read(&config_path)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let (tx, mut rx) = mpsc::channel::<Value>(256);
    let runtime = Runtime::new(tx.clone());
    let server = Server {
        storage,
        runtime: runtime.clone(),
        config_path,
        config: Arc::new(Mutex::new(Config {
            key: std::env::var("SUBQ_API_KEY").unwrap_or_default(),
            search_key: std::env::var("BRAVE_SEARCH_API_KEY")
                .unwrap_or_default()
                .trim()
                .into(),
            model: agent_models::current_model(
                saved["model"]
                    .as_str()
                    .unwrap_or(agent_models::DEFAULT_MODEL),
            )
            .into(),
            max_steps: saved["max_steps"]
                .as_u64()
                .unwrap_or(DEFAULT_MAX_STEPS)
                .clamp(1, MAX_MAX_STEPS) as usize,
            context_budget_bytes: saved["context_budget_bytes"]
                .as_u64()
                .unwrap_or(agent_context::DEFAULT_REPO_BUDGET as u64)
                .clamp(32 * 1024, 4 * 1024 * 1024) as usize,
        })),
    };
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut b = serde_json::to_vec(&v)?;
            b.push(b'\n');
            out.write_all(&b).await?;
            out.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let mut stdin = BufReader::new(tokio::io::stdin());
    loop {
        let mut bytes = Vec::new();
        let count = (&mut stdin)
            .take((agent_protocol::MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .await?;
        if count == 0 {
            break;
        }
        if bytes.len() > agent_protocol::MAX_FRAME {
            eprintln!("Protocol frame exceeded limit");
            break;
        }
        let line = String::from_utf8(bytes);
        let request = line
            .map_err(anyhow::Error::from)
            .and_then(|line| Request::parse(&line));
        match request {
            Ok(r) => {
                let s = server.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let value = reply(r.id.clone(), s.dispatch(&r).await);
                    let _ = tx.send(value).await;
                });
            }
            Err(e) => {
                let _ = tx.send(failure(Value::Null, -32700, &e.to_string())).await;
            }
        }
    }
    for job in runtime.jobs.lock().await.values() {
        job.cancel.cancel();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    writer.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_compacts_completed_tools_but_not_pending_approvals() {
        let big = "é".repeat(RESUME_OUTPUT_BYTES);
        let mut completed = json!({
            "id":"t1","name":"apply_patch","status":"completed",
            "arguments":{"path":"a.txt","new_text":big.clone()},
            "output":big.clone(),
            "preview":{"path":"a.txt","before":"","after":big.clone()}
        });
        compact_tool(&mut completed);
        assert_eq!(completed["details_omitted"], true);
        assert_eq!(completed["has_preview"], true);
        assert!(completed.get("preview").is_none());
        assert_eq!(completed["arguments"]["path"], "a.txt");
        assert_eq!(completed["arguments"]["new_text"], "[omitted]");
        let output = completed["output"].as_str().unwrap();
        assert!(output.len() <= RESUME_OUTPUT_BYTES && output.chars().all(|c| c == 'é'));

        let mut small = json!({"id":"t2","name":"read_file","status":"completed","arguments":{"path":"b"},"output":"ok"});
        let before = small.clone();
        compact_tool(&mut small);
        assert_eq!(small, before);

        let mut pending = json!({"id":"t3","name":"apply_patch","status":"approval","arguments":{"path":"c"},"preview":{"path":"c","before":"","after":big}});
        let before = pending.clone();
        compact_tool(&mut pending);
        assert_eq!(pending, before);
    }

    #[tokio::test]
    async fn settings_writes_replace_the_file_or_leave_it() {
        let dir = std::env::temp_dir().join(format!("substrate-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        write_config(&path, b"{\"max_steps\":64}").await.unwrap();
        write_config(&path, b"{\"max_steps\":96}").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"max_steps\":96}");
        // A directory in the way makes the rename fail; nothing is left behind.
        let blocked = dir.join("blocked.json");
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        assert!(write_config(&blocked, b"{}").await.is_err());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_replies_become_errors() {
        let ok = reply(json!(1), Ok(json!("small")));
        assert_eq!(ok["result"], "small");
        let big = reply(json!(2), Ok(json!("x".repeat(MAX_RESPONSE_BYTES))));
        assert_eq!(big["id"], 2);
        assert!(
            big["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Response too large")
        );
    }
}

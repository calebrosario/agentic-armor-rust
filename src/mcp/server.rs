use crate::config::Config;
use crate::docker::{
    is_pid_exhaustion_error, task_network_name, ArmorContainerConfig, ContainerRuntime,
    ExecRequest, KillOutcome, Mount, NetworkConfig,
};
use crate::error::{ArmorError, ArmorResult};
use crate::task::{Task, TaskLifecycle, TaskRegistry};
use chrono::Utc;
use mcp_sdk::{CallToolResult, McpServer, StdioTransport, ToolBuilder};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tracing::{error, info, warn};

const MAX_CONCURRENT_CONTAINERS: usize = 10;

static TOMBSTONE_PATH: OnceLock<PathBuf> = OnceLock::new();

#[derive(serde::Serialize, serde::Deserialize)]
struct Tombstone {
    ts: String,
    task_id: String,
    event_type: String,
    message: String,
}

fn write_tombstone(path: &Path, task_id: &str, event_type: &str, message: &str) {
    use std::io::Write;
    let entry = Tombstone {
        ts: Utc::now().to_rfc3339(),
        task_id: task_id.to_string(),
        event_type: event_type.to_string(),
        message: message.to_string(),
    };
    let line = match serde_json::to_string(&entry) {
        Ok(line) => line,
        Err(e) => {
            warn!(
                "TOMBSTONE SERIALIZE FAILED for task {} ({}): {} — this audit event is lost",
                task_id, event_type, e
            );
            return;
        }
    };
    let attempt = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{}", line));
    if let Err(e) = attempt {
        warn!(
            "TOMBSTONE WRITE FAILED for task {} ({}): {} — this audit event is lost",
            task_id, event_type, e
        );
    }
}

/// Replays tombstoned audit events into the database at boot. Fully replayed
/// and unparseable lines are removed (the latter cannot become evidence);
/// lines whose database insert failed are kept for the next boot.
pub async fn replay_tombstones(registry: &TaskRegistry, path: &Path) -> usize {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            warn!(
                "Tombstone read failed ({}): {} — keeping file for next boot",
                path.display(),
                e
            );
            return 0;
        }
    };
    let mut replayed = 0usize;
    let mut retained: Vec<String> = Vec::new();
    for line in content.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Tombstone>(line) {
            Ok(tombstone) => {
                let message = format!(
                    "[replayed from tombstone, originally recorded {}] {}",
                    tombstone.ts, tombstone.message
                );
                match registry
                    .add_event(&tombstone.task_id, &tombstone.event_type, &message)
                    .await
                {
                    Ok(()) => replayed += 1,
                    Err(e) => {
                        warn!(
                            "Tombstone replay insert failed for task {} ({}): {} — kept for next boot",
                            tombstone.task_id, tombstone.event_type, e
                        );
                        retained.push(line.to_string());
                    }
                }
            }
            Err(e) => {
                warn!("Dropping unparseable tombstone line: {}", e);
            }
        }
    }
    if retained.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Err(e) = std::fs::write(path, format!("{}\n", retained.join("\n"))) {
        warn!("Tombstone rewrite failed ({}): {}", path.display(), e);
    }
    if replayed > 0 {
        info!(
            "Recovered {} audit events that were written while the database was unavailable",
            replayed
        );
    }
    replayed
}

pub async fn start(
    config: Arc<Config>,
    runtime: Arc<dyn ContainerRuntime>,
    registry: Arc<TaskRegistry>,
    lifecycle: Arc<TaskLifecycle>,
) -> ArmorResult<()> {
    let _ = TOMBSTONE_PATH.set(config.tombstone_path.clone());
    let server = Arc::new(
        McpServer::new("agentic-armor", "0.4.0").handler_timeout(config.handler_timeout_secs),
    );

    register_task_create(&server, &config, &runtime, &registry, &lifecycle).await;
    register_task_exec(&server, &runtime, &lifecycle, &registry, &config).await;
    register_task_upload(&server, &runtime, &lifecycle, &config, &registry).await;
    register_task_download(&server, &runtime, &lifecycle, &config, &registry).await;
    register_task_list(&server, &registry).await;
    register_task_stop(&server, &runtime, &lifecycle, &registry).await;
    register_task_delete(&server, &runtime, &lifecycle, &registry).await;
    register_task_logs(&server, &registry).await;

    info!("Agentic Armor MCP server starting (8 tools, stdio)");
    StdioTransport::serve(server)
        .await
        .map_err(|e| ArmorError::Mcp(e.to_string()))?;
    Ok(())
}

async fn register_task_create(
    server: &Arc<McpServer>,
    config: &Arc<Config>,
    runtime: &Arc<dyn ContainerRuntime>,
    registry: &Arc<TaskRegistry>,
    lifecycle: &Arc<TaskLifecycle>,
) {
    let rt = runtime.clone();
    let reg = registry.clone();
    let lc = lifecycle.clone();
    let cfg = config.clone();
    let create_gate = Arc::new(tokio::sync::Mutex::new(()));

    server.register_tool(
        ToolBuilder::new("task_create")
            .description("Create a new task sandbox with a hardened Docker container. Network is disabled by default; pass network='bridge' only when the task needs package installs or git clone.")
            .schema(json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string", "pattern": "^[a-zA-Z0-9_-]+$", "maxLength": 58 },
                    "name": { "type": "string" },
                    "owner": { "type": "string" },
                    "image": { "type": "string" },
                    "blockNpmScripts": {
                        "type": "boolean",
                        "description": "When true, sets npm_config_ignore_scripts=1 in the container — package lifecycle scripts (pre/postinstall) will not run. Recommended when installing untrusted dependencies."
                    },
                    "network": {
                        "type": "string",
                        "enum": ["none", "bridge"],
                        "description": "Network mode. 'none' (default): no network access. 'bridge': outbound internet for package installs (npm install, git clone, pip install)."
                    }
                },
                "required": ["taskId", "name"]
            }))
            .handler(move |args| {
                let rt = rt.clone();
                let reg = reg.clone();
                let lc = lc.clone();
                let cfg = cfg.clone();
                let create_gate = create_gate.clone();
                async move {
                    let task_id = match arg_str(&args, "taskId") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };

                    if let Err(e) = validate_task_id(task_id) {
                        return Ok(CallToolResult::error(e));
                    }

                    let name = match arg_opt_str(&args, "name") {
                        Ok(v) => v.unwrap_or("task"),
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let owner = match arg_opt_str(&args, "owner") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let image = match arg_opt_str(&args, "image") {
                        Ok(v) => v.unwrap_or("opencode-sandbox-developer:latest"),
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let block_npm_scripts = match args.get("blockNpmScripts") {
                        None => false,
                        Some(v) => match v.as_bool() {
                            Some(b) => b,
                            None => {
                                return Ok(CallToolResult::error(format!(
                                    "argument 'blockNpmScripts' must be a boolean, got {}",
                                    type_name(v)
                                )))
                            }
                        },
                    };
                    let network_mode = match arg_opt_str(&args, "network") {
                        Ok(v) => v.unwrap_or("none"),
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };

                    if !is_valid_network_mode(network_mode) {
                        return Ok(CallToolResult::error("Invalid network mode: allowed values are 'none' and 'bridge'."));
                    }

                    if !cfg.allowed_images.iter().any(|img| img == image) {
                        return Ok(CallToolResult::error("Image not allowed. Use a pre-approved sandbox image (configure via ALLOWED_IMAGES)."));
                    }

                    let _create_gate = create_gate.lock().await;
                    let active = match reg.count_active().await {
                        Ok(n) => n as usize,
                        Err(e) => {
                            return Ok(CallToolResult::error(format!(
                                "Concurrency check failed (database error) — refusing to create: {}",
                                e
                            )))
                        }
                    };
                    if active >= MAX_CONCURRENT_CONTAINERS {
                        return Ok(CallToolResult::error(
                            format!("Maximum concurrent containers ({}) reached. Delete existing tasks first. Active: {}", MAX_CONCURRENT_CONTAINERS, active)
                        ));
                    }

                    let task = match lc.create_task(task_id, name, owner).await {
                        Ok(t) => t,
                        Err(e) => return Ok(CallToolResult::error(format!("Task creation failed: {}", e))),
                    };
                    drop(_create_gate);

                    let per_task_network = if network_mode == "bridge" {
                        Some(task_network_name(task_id))
                    } else {
                        None
                    };

                    if let Some(net) = &per_task_network {
                        if let Err(e) = rt.create_network(net).await {
                            error!("Network creation failed for task {}: {}", task_id, e);
                            let cleaned = rollback_task_create(&rt, &reg, &lc, task_id, None, None).await;
                            return Ok(CallToolResult::error(format!("Network creation failed: {}{}", e, cleanup_warning(cleaned))));
                        }
                    }

                    let network = match &per_task_network {
                        Some(net) => NetworkConfig::Bridge { network: net.clone() },
                        None => NetworkConfig::None,
                    };

                    let container_config = ArmorContainerConfig {
                        name: format!("armor-{}", task.id),
                        image: image.to_string(),
                        command: Some(vec!["sleep".into(), "infinity".into()]),
                        network,
                        memory_limit: Some(cfg.container_memory_mb * 1024 * 1024),
                        cpu_shares: Some(cfg.container_cpu_shares),
                        pids_limit: Some(cfg.container_pids_limit),
                        env: npm_scripts_blocked_env(block_npm_scripts),
                        mounts: Some(default_task_mounts_for(rt.runtime_name())),
                        ..Default::default()
                    };

                    let container_id = match rt.create_container(&container_config).await {
                        Ok(id) => {
                            if block_npm_scripts {
                                audit_event(&reg, task_id, "npm_scripts_blocked", "npm lifecycle scripts disabled via blockNpmScripts=true").await;
                            }
                            if network_mode == "bridge" {
                                warn!("Task {} created with network access (isolated bridge {})", task_id, task_network_name(task_id));
                                audit_event(&reg, task_id, "network_enabled", "Container created with isolated per-task bridge networking").await;
                            }
                            id
                        }
                        Err(e) => {
                            error!("Container creation failed for task {}: {}", task_id, e);
                            let cleaned = rollback_task_create(&rt, &reg, &lc, task_id, None, per_task_network.as_deref()).await;
                            return Ok(CallToolResult::error(format!("Container creation failed: {}{}", e, cleanup_warning(cleaned))));
                        }
                    };

                    if let Err(e) = rt.start_container(&container_id).await {
                        error!("Container start failed for {}: {}", container_id, e);
                        let cleaned = rollback_task_create(&rt, &reg, &lc, task_id, Some(&container_id), per_task_network.as_deref()).await;
                        return Ok(CallToolResult::error(format!("Container start failed: {}{}", e, cleanup_warning(cleaned))));
                    }

                    if let Err(e) = reg.set_container_id(task_id, &container_id).await {
                        error!("Failed to persist containerId: {}", e);
                        let cleaned = rollback_task_create(&rt, &reg, &lc, task_id, Some(&container_id), per_task_network.as_deref()).await;
                        return Ok(CallToolResult::error(format!("Failed to associate container: {}{}", e, cleanup_warning(cleaned))));
                    }

                    let status = match lc.mark_running(task_id).await {
                        Ok(()) => "running",
                        Err(e) => {
                            warn!(
                                "Failed to mark task {} as running in the registry ({}) — task_list will show 'pending'",
                                task_id, e
                            );
                            "pending"
                        }
                    };

                    audit_event(&reg, task_id, "container_created", &format!("Container {} started", container_id)).await;

                    Ok(CallToolResult::text(json!({
                        "success": true,
                        "taskId": task.id,
                        "name": task.name,
                        "containerId": container_id,
                        "status": status
                    }).to_string()))
                }
            }),
    ).await;
}

async fn register_task_exec(
    server: &Arc<McpServer>,
    runtime: &Arc<dyn ContainerRuntime>,
    lifecycle: &Arc<TaskLifecycle>,
    registry: &Arc<TaskRegistry>,
    config: &Arc<Config>,
) {
    let rt = runtime.clone();
    let lc = lifecycle.clone();
    let reg = registry.clone();
    let handler_secs = config.handler_timeout_secs;

    server.register_tool(
        ToolBuilder::new("task_exec")
            .description("Execute a command inside a task's Docker container")
            .schema(json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "command": { "type": "array", "items": { "type": "string" } },
                    "env": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional KEY=VALUE environment entries applied to this exec"
                    },
                    "timeout": {
                        "type": "number",
                        "description": "milliseconds before the warden kills the exec; must stay under the handler ceiling (AA_HANDLER_TIMEOUT_SECS, default 900s)"
                    }
                },
                "required": ["taskId", "command"]
            }))
            .handler(move |args| {
                let rt = rt.clone();
                let lc = lc.clone();
                let reg = reg.clone();
                async move {
                    let task_id = match arg_str(&args, "taskId") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let command = match arg_str_array(&args, "command") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let timeout_ms = match arg_u64(&args, "timeout") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let env = match arg_opt_str_array(&args, "env") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    let ceiling_ms = handler_secs.saturating_sub(1).saturating_mul(1000);
                    if timeout_ms.is_some_and(|ms| ms > ceiling_ms) {
                        return Ok(CallToolResult::error(format!(
                            "timeout {}ms exceeds the tool handler ceiling of {}s: the handler would be cancelled before the timeout kill could run and report honestly. Use a shorter timeout or raise AA_HANDLER_TIMEOUT_SECS.",
                            timeout_ms.unwrap_or_default(),
                            handler_secs
                        )));
                    }

                    let audit_cmd = audit_command(&command);

                    let container_id = match lc.get_container_id(task_id).await {
                        Ok(id) => id,
                        Err(e) => {
                            audit_event(&reg, task_id, "exec_logged", &format!("exec rejected (task not found): {}", audit_cmd)).await;
                            return Ok(CallToolResult::error(format!("Cannot find container: {}", e)));
                        }
                    };

                    let result = match rt.exec_in_container(&container_id, &ExecRequest {
                        command,
                        timeout_ms,
                        env,
                        ..Default::default()
                    }).await {
                        Ok(r) => r,
                        Err(e) => {
                            let hint = if is_pid_exhaustion_error(&e) {
                                " (task resource budget exhausted — stop runaway processes inside the task, or task_delete and recreate it)"
                            } else {
                                ""
                            };
                            audit_event(&reg, task_id, "exec_logged", &format!("exec error ({}): {}", e, audit_cmd)).await;
                            return Ok(CallToolResult::error(format!("Exec failed: {}{}", e, hint)));
                        }
                    };

                    let audit_msg = exec_audit_message(result.exit_code, result.duration_ms, result.kill_outcome, &audit_cmd);
                    audit_event(&reg, task_id, "exec_logged", &audit_msg).await;

                    let fork_hint = if result.stderr.contains("can't fork")
                        || result.stderr.contains("Cannot fork")
                        || result.stdout.contains("can't fork")
                    {
                        " — task resource budget exhausted: stop runaway processes inside the task, or task_delete and recreate it"
                    } else {
                        ""
                    };

                    let stderr = render_exec_stderr(&result.stderr, &result.notes, fork_hint);

                    Ok(CallToolResult::text(json!({
                        "success": result.exit_code == 0,
                        "exitCode": result.exit_code,
                        "stdout": result.stdout,
                        "stderr": stderr,
                        "durationMs": result.duration_ms
                    }).to_string()))
                }
            }),
    ).await;
}

async fn register_task_upload(
    server: &Arc<McpServer>,
    runtime: &Arc<dyn ContainerRuntime>,
    lifecycle: &Arc<TaskLifecycle>,
    config: &Arc<Config>,
    registry: &Arc<TaskRegistry>,
) {
    let rt = runtime.clone();
    let lc = lifecycle.clone();
    let cfg = config.clone();
    let reg = registry.clone();

    server.register_tool(
        ToolBuilder::new("task_upload")
            .description("Write a file into a task's Docker container. Restricted to /tmp/, /home/opencode/, /workspace/. Max 10MB.")
            .schema(json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["taskId", "path", "content"]
            }))
            .handler(move |args| {
                let rt = rt.clone();
                let lc = lc.clone();
                let cfg = cfg.clone();
                let reg = reg.clone();
                async move {
                    let (task_id, path, content) = match (arg_str(&args, "taskId"), arg_str(&args, "path"), arg_str(&args, "content")) {
                        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
                        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return Ok(CallToolResult::error(e)),
                    };

                    if let Err(e) = validate_path(path, &cfg) {
                        return Ok(CallToolResult::error(e));
                    }

                    if content.len() > 10 * 1024 * 1024 {
                        return Ok(CallToolResult::error("Content exceeds 10MB limit"));
                    }

                    let container_id = match lc.get_container_id(task_id).await {
                        Ok(id) => id,
                        Err(e) => return Ok(CallToolResult::error(format!("Cannot find container: {}", e))),
                    };

                    let resolved = match resolve_path_in_container(&rt, &container_id, path, false).await {
                        Ok(r) => r,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    if let Err(e) = validate_path(&resolved, &cfg) {
                        return Ok(CallToolResult::error(format!("Path escapes allowed roots via symlink: {}", e)));
                    }

                    let b64 = base64_encode(content);
                    for script in upload_chunk_commands(&resolved, &b64) {
                        let result = match rt.exec_in_container(&container_id, &ExecRequest {
                            command: vec!["sh".into(), "-c".into(), script],
                            timeout_ms: Some(60_000),
                            ..Default::default()
                        }).await {
                            Ok(r) => r,
                            Err(e) => {
                                audit_event(&reg, task_id, "upload_failed", &format!("upload {} exec error: {}", path, e)).await;
                                return Ok(CallToolResult::error(format!("Upload failed: {}", e)));
                            }
                        };
                        if result.exit_code != 0 {
                            let rendered = render_exec_stderr(&result.stderr, &result.notes, "");
                            audit_event(&reg, task_id, "upload_failed", &format!("upload {} failed (exit={}): {}", path, result.exit_code, rendered)).await;
                            return Ok(CallToolResult::error(format!("Upload failed: {}", rendered)));
                        }
                    }

                    let audited = audit_event(&reg, task_id, "file_uploaded", &format!("upload {} bytes -> {}", content.len(), path)).await;

                    Ok(CallToolResult::text(json!({
                        "success": true,
                        "path": path,
                        "bytes": content.len(),
                        "audited": audited
                    }).to_string()))
                }
            }),
    ).await;
}

async fn register_task_download(
    server: &Arc<McpServer>,
    runtime: &Arc<dyn ContainerRuntime>,
    lifecycle: &Arc<TaskLifecycle>,
    config: &Arc<Config>,
    registry: &Arc<TaskRegistry>,
) {
    let rt = runtime.clone();
    let lc = lifecycle.clone();
    let cfg = config.clone();
    let reg = registry.clone();

    server.register_tool(
        ToolBuilder::new("task_download")
            .description("Read a file from a task's Docker container. Restricted to /tmp/, /home/opencode/, /workspace/. Max 10MB. Text files return encoding=\"utf8\"; binary files return base64 with encoding=\"base64\" — decode before use.")
            .schema(json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["taskId", "path"]
            }))
            .handler(move |args| {
                let rt = rt.clone();
                let lc = lc.clone();
                let cfg = cfg.clone();
                let reg = reg.clone();
                async move {
                    let (task_id, path) = match (arg_str(&args, "taskId"), arg_str(&args, "path")) {
                        (Ok(a), Ok(b)) => (a, b),
                        (Err(e), _) | (_, Err(e)) => return Ok(CallToolResult::error(e)),
                    };

                    if let Err(e) = validate_path(path, &cfg) {
                        return Ok(CallToolResult::error(e));
                    }

                    let container_id = match lc.get_container_id(task_id).await {
                        Ok(id) => id,
                        Err(e) => return Ok(CallToolResult::error(format!("Cannot find container: {}", e))),
                    };

                    let resolved = match resolve_path_in_container(&rt, &container_id, path, true).await {
                        Ok(r) => r,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };
                    if let Err(e) = validate_path(&resolved, &cfg) {
                        return Ok(CallToolResult::error(format!("Path escapes allowed roots via symlink: {}", e)));
                    }

                    let max_bytes = 10 * 1024 * 1024;
                    let result = match rt.exec_in_container(&container_id, &ExecRequest {
                        command: vec!["sh".into(), "-c".into(), format!("head -c {} {} | base64 | tr -d '\\n'", max_bytes, shell_quote(&resolved))],
                        timeout_ms: Some(30_000),
                        ..Default::default()
                    }).await {
                        Ok(r) => r,
                        Err(e) => {
                            audit_event(&reg, task_id, "download_failed", &format!("download {} exec error: {}", path, e)).await;
                            return Ok(CallToolResult::error(format!("Download failed: {}", e)));
                        }
                    };

                    if result.exit_code != 0 {
                        let rendered = render_exec_stderr(&result.stderr, &result.notes, "");
                        audit_event(&reg, task_id, "download_failed", &format!("download {} failed (exit={}): {}", path, result.exit_code, rendered)).await;
                        return Ok(CallToolResult::error(format!("Download failed: {}", rendered)));
                    }

                    let downloaded = match decode_download_payload(&result.stdout, max_bytes) {
                        Ok(v) => v,
                        Err(e) => {
                            audit_event(&reg, task_id, "download_failed", &format!("download {} decode error: {}", path, e)).await;
                            return Ok(CallToolResult::error(format!("Download failed: container output was not valid base64: {}", e)));
                        }
                    };

                    let audited = audit_event(&reg, task_id, "file_downloaded", &format!("download {} -> {} bytes (encoding={}, truncated={})", path, downloaded.bytes, downloaded.encoding, downloaded.truncated)).await;

                    Ok(CallToolResult::text(json!({
                        "success": true,
                        "path": path,
                        "content": downloaded.content,
                        "encoding": downloaded.encoding,
                        "bytes": downloaded.bytes,
                        "truncated": downloaded.truncated,
                        "audited": audited
                    }).to_string()))
                }
            }),
    ).await;
}

async fn register_task_list(server: &Arc<McpServer>, registry: &Arc<TaskRegistry>) {
    let reg = registry.clone();

    server
        .register_tool(
            ToolBuilder::new("task_list")
                .description("List all tasks")
                .schema(json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "number" }
                    }
                }))
                .handler(move |args| {
                    let reg = reg.clone();
                    async move {
                        let limit = match args.get("limit") {
                            None => 100,
                            Some(v) => match v.as_i64() {
                                Some(n) => n.clamp(1, 1000),
                                None => {
                                    return Ok(CallToolResult::error(format!(
                                        "argument 'limit' must be an integer, got {}",
                                        type_name(v)
                                    )))
                                }
                            },
                        };
                        let tasks = match reg.list(limit).await {
                            Ok(t) => t,
                            Err(e) => {
                                return Ok(CallToolResult::error(format!("Database error: {}", e)))
                            }
                        };

                        Ok(CallToolResult::text(
                            json!({
                                "tasks": tasks.iter().map(task_summary_json).collect::<Vec<_>>(),
                                "count": tasks.len()
                            })
                            .to_string(),
                        ))
                    }
                }),
        )
        .await;
}

async fn register_task_stop(
    server: &Arc<McpServer>,
    runtime: &Arc<dyn ContainerRuntime>,
    lifecycle: &Arc<TaskLifecycle>,
    registry: &Arc<TaskRegistry>,
) {
    let rt = runtime.clone();
    let lc = lifecycle.clone();
    let reg = registry.clone();

    server
        .register_tool(
            ToolBuilder::new("task_stop")
                .description("Stop a running task and cancel it")
                .schema(json!({
                    "type": "object",
                    "properties": { "taskId": { "type": "string" } },
                    "required": ["taskId"]
                }))
                .handler(move |args| {
                    let rt = rt.clone();
                    let lc = lc.clone();
                    let reg = reg.clone();
                    async move {
                        let task_id = match arg_str(&args, "taskId") {
                            Ok(v) => v,
                            Err(e) => return Ok(CallToolResult::error(e)),
                        };

                        match lc.get_container_id(task_id).await {
                            Ok(container_id) => {
                                if let Err(e) = rt.stop_container(&container_id, 10).await {
                                    if is_already_stopped_error(&e.to_string()) {
                                        audit_event(&reg, task_id, "stop_skipped", &format!("container {} already stopped", container_id)).await;
                                    } else {
                                        warn!("Failed to stop container {}: {}", container_id, e);
                                        audit_event(&reg, task_id, "stop_failed", &format!("container {} stop failed ({}): task NOT cancelled — retry task_stop or task_delete", container_id, e)).await;
                                        return Ok(CallToolResult::error(format!(
                                            "Failed to stop container {} ({}). The task was NOT cancelled and the container may still be running — retry task_stop or task_delete.",
                                            container_id, e
                                        )));
                                    }
                                }
                            }
                            Err(ArmorError::ContainerNotAssociated(_)) => {}
                            Err(e) => {
                                return Ok(CallToolResult::error(format!("Cannot determine container for task: {}", e)));
                            }
                        }

                        let task = match lc.cancel_task(task_id).await {
                            Ok(t) => t,
                            Err(e) => {
                                return Ok(CallToolResult::error(format!("Cancel failed: {}", e)))
                            }
                        };

                        Ok(CallToolResult::text(
                            json!({
                                "success": true,
                                "taskId": task.id,
                                "status": "cancelled"
                            })
                            .to_string(),
                        ))
                    }
                }),
        )
        .await;
}

async fn register_task_delete(
    server: &Arc<McpServer>,
    runtime: &Arc<dyn ContainerRuntime>,
    lifecycle: &Arc<TaskLifecycle>,
    registry: &Arc<TaskRegistry>,
) {
    let rt = runtime.clone();
    let lc = lifecycle.clone();
    let reg = registry.clone();

    server.register_tool(
        ToolBuilder::new("task_delete")
            .description("Delete a task and destroy its container + network. Returns alreadyGone=true when the taskId never existed (idempotent); audit events are retained")
            .schema(json!({
                "type": "object",
                "properties": { "taskId": { "type": "string" } },
                "required": ["taskId"]
            }))
            .handler(move |args| {
                let rt = rt.clone();
                let lc = lc.clone();
                let reg = reg.clone();
                async move {
                    let task_id = match arg_str(&args, "taskId") {
                        Ok(v) => v,
                        Err(e) => return Ok(CallToolResult::error(e)),
                    };

                    let container_id = lc.get_container_id(task_id).await.ok();
                    let had_task = match lc.get_task(task_id).await {
                        Ok(_) => true,
                        Err(ArmorError::TaskNotFound(_)) => false,
                        Err(_) => true,
                    };

                    let destroy_target = match container_id.as_deref() {
                        Some(cid) => cid.to_string(),
                        None => format!("armor-{}", task_id),
                    };
                    if let Err(e) = rt.destroy_container(&destroy_target).await {
                        if is_no_such_container_error(&e.to_string()) {
                            audit_event(&reg, task_id, "destroy_skipped", &format!("container {} already gone", destroy_target)).await;
                        } else {
                            warn!("Failed to destroy container {} for task {}: {} — container may still be running on the host", destroy_target, task_id, e);
                            audit_event(&reg, task_id, "destroy_failed", &format!("container {} destroy failed ({}): task row retained — retry task_delete", destroy_target, e)).await;
                            return Ok(CallToolResult::error(format!(
                                "Failed to destroy container {} ({}). The task row was retained so the container cannot be orphaned — retry task_delete once the runtime is healthy.",
                                destroy_target, e
                            )));
                        }
                    }
                    if let Err(e) = rt.remove_network(&task_network_name(task_id)).await {
                        // NB: match on "not found" alone — Docker API 404s interpolate the
                        // network name ("network armor-<id> not found"), which defeats a literal
                        // "network not found" substring check. "no such network" covers the CLI
                        // phrasing. Both mean: already gone = idempotent success, not a failure.
                        let msg = e.to_string().to_lowercase();
                        if !msg.contains("not found") && !msg.contains("no such network") {
                            warn!("Failed to remove network for task {}: {}", task_id, e);
                            audit_event(&reg, task_id, "network_remove_failed", &format!("network {} removal failed: {}", task_network_name(task_id), e)).await;
                        }
                    }

                    if let Err(e) = lc.delete_task(task_id).await {
                        return Ok(CallToolResult::error(format!("Delete failed: {}", e)));
                    }

                    Ok(CallToolResult::text(json!({
                        "success": true,
                        "taskId": task_id,
                        "alreadyGone": !had_task
                    }).to_string()))
                }
            }),
    ).await;
}

async fn register_task_logs(server: &Arc<McpServer>, registry: &Arc<TaskRegistry>) {
    let reg = registry.clone();

    server
        .register_tool(
            ToolBuilder::new("task_logs")
                .description("Retrieve execution logs for a task")
                .schema(json!({
                    "type": "object",
                    "properties": {
                        "taskId": { "type": "string" },
                        "limit": { "type": "number" }
                    },
                    "required": ["taskId"]
                }))
                .handler(move |args| {
                    let reg = reg.clone();
                    async move {
                        let task_id = match arg_str(&args, "taskId") {
                            Ok(v) => v,
                            Err(e) => return Ok(CallToolResult::error(e)),
                        };
                        let limit = match args.get("limit") {
                            None => 100,
                            Some(v) => match v.as_i64() {
                                Some(n) => n.clamp(1, 1000),
                                None => {
                                    return Ok(CallToolResult::error(format!(
                                        "argument 'limit' must be an integer, got {}",
                                        type_name(v)
                                    )))
                                }
                            },
                        };

                        let logs = match reg.get_logs(task_id, limit).await {
                            Ok(l) => l,
                            Err(e) => {
                                return Ok(CallToolResult::error(format!("Database error: {}", e)))
                            }
                        };

                        Ok(CallToolResult::text(
                            json!({
                                "taskId": task_id,
                                "count": logs.len(),
                                "logs": logs
                            })
                            .to_string(),
                        ))
                    }
                }),
        )
        .await;
}

async fn rollback_task_create(
    rt: &Arc<dyn ContainerRuntime>,
    reg: &TaskRegistry,
    lc: &TaskLifecycle,
    task_id: &str,
    container_id: Option<&str>,
    network_name: Option<&str>,
) -> bool {
    let mut fully_cleaned = true;
    if let Some(cid) = container_id {
        if let Err(e) = rt.destroy_container(cid).await {
            warn!(
                "Rollback: container destroy failed for {}: {} — container may remain on host",
                cid, e
            );
            audit_event(reg, task_id, "destroy_failed", &format!("rollback: container {} destroy failed ({}): container may remain on host — run task_delete {} to clean it up", cid, e, task_id)).await;
            fully_cleaned = false;
        }
    }
    if let Some(net) = network_name {
        if let Err(e) = rt.remove_network(net).await {
            // Same idempotence guard as the delete path: an already-gone network
            // (404 "network <name> not found" / "no such network") is success, not a
            // rollback failure — it must not mark the create as not-fully-cleaned.
            let msg = e.to_string().to_lowercase();
            if !msg.contains("not found") && !msg.contains("no such network") {
                warn!(
                    "Rollback: network removal failed for {}: {} — orphaned network, remove manually",
                    net, e
                );
                audit_event(
                    reg,
                    task_id,
                    "network_remove_failed",
                    &format!("rollback: network {} removal failed: {}", net, e),
                )
                .await;
                fully_cleaned = false;
            }
        }
    }
    if let Err(e) = lc.delete_task(task_id).await {
        error!("Rollback failed: task {} row not removed ({}) — it now counts toward the concurrency cap; delete it manually", task_id, e);
        fully_cleaned = false;
    }
    fully_cleaned
}

fn cleanup_warning(fully_cleaned: bool) -> &'static str {
    if fully_cleaned {
        ""
    } else {
        " (rollback incomplete: a container or network may remain on the host — run task_delete to clean it up)"
    }
}

pub fn task_tmpfs_options(size_mb: usize) -> String {
    format!("size={}m,uid=1001,gid=1001,mode=0775", size_mb)
}

pub fn default_task_mounts() -> Vec<Mount> {
    default_task_mounts_for("docker")
}

/// Docker accepts tmpfs ownership options (uid=/gid=); podman 4.x rejects them
/// ("unknown mount option \"uid=1001\"") across rootless, rootful, crun and runc.
/// The portable podman equivalent is a sticky world-writable tmpfs (mode=1777,
/// the /tmp pattern): the sandbox uid creates and owns its files, and the sticky
/// bit blocks cross-owner deletion within the single-uid container.
pub fn default_task_mounts_for(runtime: &str) -> Vec<Mount> {
    let opts_for = |size: &str| {
        if runtime == "podman" {
            format!("size={size},mode=1777")
        } else {
            format!("size={size},uid=1001,gid=1001,mode=0775")
        }
    };
    vec![
        Mount {
            target: "/tmp".into(),
            source: String::new(),
            mount_type: "tmpfs".into(),
            read_only: None,
            tmpfs_options: Some(opts_for("64m")),
        },
        Mount {
            target: "/home/opencode".into(),
            source: String::new(),
            mount_type: "tmpfs".into(),
            read_only: None,
            tmpfs_options: Some(opts_for("64m")),
        },
        Mount {
            target: "/workspace".into(),
            source: String::new(),
            mount_type: "tmpfs".into(),
            read_only: None,
            tmpfs_options: Some(opts_for("256m")),
        },
    ]
}

pub fn task_summary_json(t: &Task) -> serde_json::Value {
    json!({
        "id": t.id,
        "name": t.name,
        "status": t.status.to_lowercase(),
        "owner": t.owner,
        "createdAt": t.created_at
    })
}

pub fn is_already_stopped_error(err: &str) -> bool {
    let m = err.to_lowercase();
    m.contains("already stopped") || m.contains("not running") || m.contains("status code 304")
}

pub fn is_no_such_container_error(err: &str) -> bool {
    let m = err.to_lowercase();
    m.contains("no such container") || m.contains("container not found")
}

pub fn is_valid_network_mode(mode: &str) -> bool {
    matches!(mode, "none" | "bridge")
}

/// Maximum taskId length. Container and per-task network names are derived as
/// `armor-<taskId>`, and the runtime caps network names at 64 chars — so the
/// id itself may be at most 58. Rejecting here, before any side effects,
/// prevents bridge tasks from failing late (after the network is created)
/// inside `docker_network_mode` with a confusing network-name error.
pub const MAX_TASK_ID_LEN: usize = 58;

pub fn validate_task_id(task_id: &str) -> Result<(), String> {
    if task_id.is_empty()
        || task_id.len() > MAX_TASK_ID_LEN
        || !task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "Invalid taskId: must match ^[a-zA-Z0-9_-]{{1,{}}}$ (the cap exists because network names 'armor-<taskId>' are limited to 64 chars)",
            MAX_TASK_ID_LEN
        ));
    }
    Ok(())
}

pub fn validate_path(path: &str, config: &Config) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err("Path must be absolute".into());
    }
    if path.contains("..") {
        return Err("Path traversal (..) not allowed".into());
    }
    if !path.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '/' || c == '.' || c == '_' || c == '@' || c == '-'
    }) {
        return Err("Path contains invalid characters".into());
    }
    if !config
        .allowed_path_prefixes
        .iter()
        .any(|prefix| path.starts_with(prefix.as_str()))
    {
        return Err(format!(
            "Path must be under one of: {:?}",
            config.allowed_path_prefixes
        ));
    }
    Ok(())
}

pub fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        None => Err(format!("missing required argument: {}", key)),
        Some(v) => v
            .as_str()
            .ok_or_else(|| format!("argument '{}' must be a string, got {}", key, type_name(v))),
    }
}

pub fn arg_opt_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("argument '{}' must be a string, got {}", key, type_name(v))),
    }
}

pub fn arg_str_array(args: &serde_json::Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None => Err(format!("missing required argument: {}", key)),
        Some(v) => v
            .as_array()
            .ok_or_else(|| format!("argument '{}' must be an array, got {}", key, type_name(v)))
            .and_then(|a| {
                a.iter()
                    .enumerate()
                    .map(|(i, e)| {
                        e.as_str().map(String::from).ok_or_else(|| {
                            format!(
                                "argument '{}'[{}] must be a string, got {}",
                                key,
                                i,
                                type_name(e)
                            )
                        })
                    })
                    .collect()
            }),
    }
}

pub fn arg_opt_str_array(
    args: &serde_json::Value,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_array()
            .ok_or_else(|| format!("argument '{}' must be an array, got {}", key, type_name(v)))
            .and_then(|a| {
                a.iter()
                    .enumerate()
                    .map(|(i, e)| {
                        e.as_str().map(String::from).ok_or_else(|| {
                            format!(
                                "argument '{}'[{}] must be a string, got {}",
                                key,
                                i,
                                type_name(e)
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Some)
            }),
    }
}

pub fn arg_u64(args: &serde_json::Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            format!(
                "argument '{}' must be a non-negative integer, got {}",
                key,
                type_name(v)
            )
        }),
    }
}

pub fn type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Container env that disables npm lifecycle scripts (pre/postinstall) when requested.
pub fn npm_scripts_blocked_env(blocked: bool) -> Option<Vec<String>> {
    if blocked {
        Some(vec!["NPM_CONFIG_IGNORE_SCRIPTS=1".into()])
    } else {
        None
    }
}

async fn audit_event(reg: &TaskRegistry, task_id: &str, event_type: &str, message: &str) -> bool {
    match reg.add_event(task_id, event_type, message).await {
        Ok(()) => true,
        Err(e) => {
            warn!(
                "AUDIT WRITE FAILED for task {} ({}): {} — parking in tombstone file",
                task_id, event_type, e
            );
            if let Some(path) = TOMBSTONE_PATH.get() {
                write_tombstone(path, task_id, event_type, message);
            }
            false
        }
    }
}

pub fn base64_encode(input: &str) -> String {
    base64_encode_bytes(input.as_bytes())
}

pub fn base64_encode_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len().div_ceil(3) * 4);
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        let _ = write!(&mut result, "{}", CHARS[((n >> 18) & 63) as usize] as char);
        let _ = write!(&mut result, "{}", CHARS[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            let _ = write!(&mut result, "{}", CHARS[((n >> 6) & 63) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            let _ = write!(&mut result, "{}", CHARS[(n & 63) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

/// Standard base64 decode (padding and stray whitespace tolerated). Downloads
/// pipe through `base64` in the container so binary files survive the exec
/// stream instead of being mangled by lossy UTF-8 conversion.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut buf: Vec<u8> = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in input.chars() {
        if c == '=' || c == '\n' || c == '\r' || c == ' ' {
            continue;
        }
        let v = CHARS
            .iter()
            .position(|&x| x as char == c)
            .ok_or_else(|| format!("invalid base64 character: {:?}", c))?;
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push((acc >> bits) as u8);
        }
    }
    Ok(buf)
}

/// Decoded result of a task_download: `content` is the exact text when the
/// file is valid UTF-8 (`encoding: "utf8"`) or the base64 string for binary
/// files (`encoding: "base64"`); `bytes` counts decoded bytes so `truncated`
/// is exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedFile {
    pub content: String,
    pub encoding: &'static str,
    pub bytes: usize,
    pub truncated: bool,
}

pub fn decode_download_payload(b64: &str, max_bytes: usize) -> Result<DownloadedFile, String> {
    let b64 = b64.trim();
    let decoded = base64_decode(b64)?;
    let bytes = decoded.len();
    let truncated = bytes >= max_bytes;
    let payload = match String::from_utf8(decoded) {
        Ok(text) => DownloadedFile {
            content: text,
            encoding: "utf8",
            bytes,
            truncated,
        },
        Err(_) => DownloadedFile {
            content: b64.to_string(),
            encoding: "base64",
            bytes,
            truncated,
        },
    };
    Ok(payload)
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn render_exec_stderr(stderr: &str, notes: &[String], fork_hint: &str) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if !stderr.is_empty() {
        parts.push(stderr.to_string());
    }
    parts.extend(notes.iter().cloned());
    if !fork_hint.is_empty() {
        parts.push(fork_hint.trim().to_string());
    }
    parts.join("\n")
}

pub fn exec_audit_message(
    exit_code: i64,
    duration_ms: u64,
    kill_outcome: KillOutcome,
    audit_cmd: &str,
) -> String {
    let mut msg = format!("exec exit={} durMs={}", exit_code, duration_ms);
    if kill_outcome != KillOutcome::NotTimedOut {
        msg.push_str(&format!(
            " timedOut=true kill={}",
            kill_outcome.audit_label()
        ));
    }
    msg.push_str(&format!(": {}", audit_cmd));
    msg
}

pub fn audit_command(command: &[String]) -> String {
    serde_json::to_string(command)
        .unwrap_or_else(|_| "[]".into())
        .chars()
        .take(512)
        .collect()
}

/// Resolves `path` inside the container (`readlink -f` on the deepest existing
/// ancestor); callers re-validate the resolved path before use. Residual risk
/// (accepted, documented in README): resolution and the write run as separate
/// execs, so an in-container process can race a path-component swap — impact
/// is confined to in-container integrity, not an escape vector.
async fn resolve_path_in_container(
    rt: &Arc<dyn ContainerRuntime>,
    container_id: &str,
    path: &str,
    follow_final: bool,
) -> Result<String, String> {
    let script = if follow_final {
        format!("readlink -f {}", shell_quote(path))
    } else {
        format!(
            "p=\"$(dirname {})\"; tail=''; while [ \"$p\" != / ] && [ ! -e \"$p\" ]; do tail=\"/$(basename \"$p\")$tail\"; p=$(dirname \"$p\"); done; echo \"$(readlink -f \"$p\")$tail/$(basename {})\"",
            shell_quote(path),
            shell_quote(path)
        )
    };
    let result = rt
        .exec_in_container(
            container_id,
            &ExecRequest {
                command: vec!["sh".into(), "-c".into(), script],
                timeout_ms: Some(10_000),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| format!("Path resolution failed: {}", e))?;
    if result.exit_code != 0 {
        return Err(format!("Path resolution failed: {}", result.stderr.trim()));
    }
    Ok(result.stdout.trim().to_string())
}

const UPLOAD_CHUNK_BYTES: usize = 48 * 1024;

pub fn upload_chunk_commands(resolved_path: &str, b64: &str) -> Vec<String> {
    let quoted = shell_quote(resolved_path);
    let symlink_guard = format!(
        "[ ! -L {} ] || {{ echo 'refusing to write through symlink' >&2; exit 1; }}",
        quoted
    );
    if b64.is_empty() {
        return vec![format!("{} && : > {}", symlink_guard, quoted)];
    }
    b64.as_bytes()
        .chunks(UPLOAD_CHUNK_BYTES)
        .enumerate()
        .map(|(i, chunk)| {
            let redirect = if i == 0 { ">" } else { ">>" };
            format!(
                "{} && mkdir -p \"$(dirname {})\" && printf %s '{}' | base64 -d {} {} || {{ rm -f {}; exit 1; }}",
                if i == 0 { &symlink_guard } else { "true" },
                quoted,
                std::str::from_utf8(chunk).unwrap_or(""),
                redirect,
                quoted,
                quoted
            )
        })
        .collect()
}

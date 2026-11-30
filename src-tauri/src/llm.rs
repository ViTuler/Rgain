use crate::db::AppSettings;
use crate::graph::{
    apply_graph_patch, extract_json_object, json_looks_truncated, normalize_graph,
    soft_validate_graph, stitch_graph_parts, validate_graph, GraphIssue,
};
use crate::ingest::{
    self, load_agent_prompt, load_book_prompt, load_repair_prompt,
};
use crate::logutil;
use serde_json::{json, Value};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const GRAPH_TIMEOUT_SECS: u64 = 600;
const PROBE_TIMEOUT_SECS: u64 = 60;
/// Fallback cap when unit count is unknown; real cap is `expected_units + slack`.
const MAX_GRAPH_PARTS_FALLBACK: usize = 64;
const LIST_PARTS_SLACK: usize = 8;

#[derive(Debug, Clone, serde::Serialize)]
pub struct IngestProgressPayload {
    pub run_id: i64,
    pub phase: String,
    pub message: String,
    pub graph: Option<Value>,
    pub repairing: bool,
}

fn emit_progress(
    app: Option<&AppHandle>,
    run_id: i64,
    phase: &str,
    message: &str,
    graph: Option<&Value>,
    repairing: bool,
) {
    let Some(app) = app else {
        return;
    };
    let payload = IngestProgressPayload {
        run_id,
        phase: phase.into(),
        message: message.into(),
        graph: graph.cloned(),
        repairing,
    };
    if let Err(err) = app.emit("ingest_progress", &payload) {
        logutil::warn(&format!("ingest_progress_emit_fail: {err}"));
    }
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut source = err.source();
    while let Some(next) = source {
        parts.push(next.to_string());
        source = next.source();
    }
    parts.join(" | ")
}

fn http_client(timeout_secs: u64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(2)
        .build()
        .map_err(|e| format!("http_client:{}", error_chain(&e)))
}

/// Allow https anywhere, or http only to loopback (local OpenAI-compatible servers).
/// Security best practice (S4): block arbitrary http SSRF / key exfiltration endpoints.
pub fn validate_api_base_url(raw: &str) -> Result<String, String> {
    let url = raw.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err("api_base_url_empty".into());
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(url);
    }
    let loopback = lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]");
    if loopback {
        return Ok(url);
    }
    Err("api_base_url_must_be_https_or_localhost_http".into())
}

fn apply_think(body: &mut Value, enabled: bool) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.insert("enable_thinking".into(), json!(enabled));
    obj.insert(
        "thinking".into(),
        json!({ "type": if enabled { "enabled" } else { "disabled" } }),
    );
}

fn think_param_rejected(status: reqwest::StatusCode, text: &str) -> bool {
    if status.as_u16() != 400 && status.as_u16() != 422 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let mentions = lower.contains("enable_thinking")
        || lower.contains("thinking")
        || lower.contains("reasoning_effort");
    let rejected = lower.contains("unknown")
        || lower.contains("unrecognized")
        || lower.contains("unexpected")
        || lower.contains("unsupported")
        || lower.contains("not support")
        || lower.contains("invalid");
    mentions && rejected
}

fn post_chat(
    settings: &AppSettings,
    body: &Value,
    timeout_secs: u64,
) -> Result<(reqwest::StatusCode, String), String> {
    let base = validate_api_base_url(&settings.api_base_url)?;
    let url = format!("{base}/chat/completions");
    let client = http_client(timeout_secs)?;
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", settings.api_key))
        .header("Content-Type", "application/json")
        // Identity avoids a truncated gzip stream being reported as a decode error.
        .header("Accept-Encoding", "identity")
        .json(body)
        .send()
        .map_err(|e| format!("http_error:{}", error_chain(&e)))?;

    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|e| format!("read_body:{}", error_chain(&e)))?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    Ok((status, text))
}

pub fn chat_completion(settings: &AppSettings, system: &str, user: &str) -> Result<String, String> {
    chat_completion_timeout(settings, system, user, GRAPH_TIMEOUT_SECS)
}

fn chat_completion_timeout(
    settings: &AppSettings,
    system: &str,
    user: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let messages = vec![
        json!({ "role": "system", "content": system }),
        json!({ "role": "user", "content": user }),
    ];
    chat_completion_messages(settings, &messages, timeout_secs)
}

fn chat_completion_messages(
    settings: &AppSettings,
    messages: &[Value],
    timeout_secs: u64,
) -> Result<String, String> {
    if settings.api_key.trim().is_empty() {
        return Err("api_key_missing".into());
    }

    let mut body = json!({
        "model": settings.model,
        "temperature": 0.2,
        "messages": messages
    });
    apply_think(&mut body, settings.think_enabled);
    logutil::info(&format!(
        "llm_req model={} think={} timeout_s={timeout_secs} messages={}",
        settings.model,
        settings.think_enabled,
        messages.len()
    ));

    let (status, text) = post_chat(settings, &body, timeout_secs)?;
    let (status, text) = if think_param_rejected(status, &text) {
        logutil::warn("llm_think_unsupported_retry_without_flag");
        if let Some(obj) = body.as_object_mut() {
            obj.remove("enable_thinking");
            obj.remove("thinking");
        }
        post_chat(settings, &body, timeout_secs)?
    } else {
        (status, text)
    };

    if !status.is_success() {
        let snippet: String = text.chars().take(500).collect();
        return Err(format!("llm_http_{status}:{snippet}"));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        let snippet: String = text.chars().take(300).collect();
        format!("llm_json:{e}; body={snippet}")
    })?;
    value
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "llm_empty_content".into())
}

fn language_label(ui_locale: &str) -> &'static str {
    match crate::db::normalize_ui_locale(ui_locale).as_str() {
        "en" => "English",
        "ja" => "Japanese",
        "ko" => "Korean",
        _ => "Chinese (Simplified)",
    }
}

fn language_appendix(ui_locale: &str) -> String {
    let lang = language_label(ui_locale);
    format!(
        "Language appendix:\nWrite human-readable strings (meta.title, meta.summary, module names, node labels, explain, story fields, term text, open_items) in {lang}. Keep JSON keys, ids, and enum tokens (axis/kind/relation) unchanged."
    )
}

/// Built-in schema prompt + language appendix + optional user prompt (user wins conflicts).
fn is_book(source_kind: &str) -> bool {
    source_kind == "book"
}

fn resolve_system_prompt(settings: &AppSettings, source_kind: &str) -> String {
    let mut system = if is_book(source_kind) {
        load_book_prompt()
    } else {
        load_agent_prompt()
    };
    system.push_str("\n\n");
    system.push_str(&language_appendix(&settings.ui_locale));
    system.push_str(
        r#"

--- Chapter-list protocol ---
1. Wait for INIT COMPLETE, then emit a chapter list. App stitches; repair may follow.
2. Each reply: EXACTLY ONE object in chapters[]. Never pack multiple chapters.
3. Complete JSON only — never truncate mid-string. Do NOT shorten explain.
4. Shape: { "part", "done", "meta"?, "chapters":[{ "chapter_key", "modules", "nodes", "edges", "terms"?, "open_items"? }] }
5. meta required on first part. Globally unique ids. Cross-chapter edges allowed after full init; prefer shared:true.
6. done=true only when every source unit is covered.
"#,
    );
    // settings.graph_merge_mode is reserved in UI and unused by this pipeline.
    let user = settings.agent_prompt.trim();
    if !user.is_empty() {
        system.push_str(
            "\n\n--- User Agent Prompt (overrides conflicting instructions above) ---\n",
        );
        system.push_str(user);
    }
    system
}

/// Init all source text → model chapter-list (multi-part) → App stitch → draft draw → background repair.
pub fn generate_graph_session(
    settings: &AppSettings,
    corpus: &str,
    source_kind: &str,
    app: Option<&AppHandle>,
    run_id: i64,
) -> Result<(Value, usize, Vec<String>), String> {
    let chunk_bytes = ingest::chunk_bytes_from_mb(settings.chunk_size_mb);
    let units = ingest::split_corpus_units_for_kind(corpus, chunk_bytes, source_kind);
    let init_batches = ingest::pack_text_batches(&units, chunk_bytes);
    let unit_count = units.len().max(1);
    let mut warnings = Vec::new();
    logutil::info(&format!(
        "llm_session_begin kind={source_kind} units={unit_count} init_batches={} chunk_size_mb={} corpus_bytes={} pipeline=init_list_app_stitch",
        init_batches.len().max(1),
        settings.chunk_size_mb,
        corpus.len()
    ));
    warnings.push(format!(
        "pipeline:init_list_app_stitch:units={unit_count}:batches={}",
        init_batches.len().max(1)
    ));

    emit_progress(
        app,
        run_id,
        "init",
        &format!("初始化输入 · {unit_count} 个章节单元"),
        None,
        false,
    );

    let system = resolve_system_prompt(settings, source_kind);
    let mut messages = vec![json!({ "role": "system", "content": system })];

    // Phase 1: feed ALL source text before any list output.
    let batch_total = init_batches.len().max(1);
    if init_batches.is_empty() {
        return Err("init_empty_corpus".into());
    }
    for (idx, batch) in init_batches.iter().enumerate() {
        let part = idx + 1;
        logutil::info(&format!(
            "llm_init_begin batch={part}/{batch_total} bytes={}",
            batch.len()
        ));
        emit_progress(
            app,
            run_id,
            "init",
            &format!("输入初始化 {part}/{batch_total}"),
            None,
            false,
        );
        let user = format!(
            "INIT DATA batch {part}/{batch_total}. This is source material only.\nDo NOT output the graph or chapter list yet.\nReply with exactly: ACK\n\nLanguage note: human-readable fields later must be in {}.\n\n{}",
            language_label(&settings.ui_locale),
            batch
        );
        messages.push(json!({ "role": "user", "content": user }));
        let reply = chat_completion_messages(settings, &messages, GRAPH_TIMEOUT_SECS)?;
        messages.push(json!({ "role": "assistant", "content": reply }));
        logutil::info(&format!("llm_init_ack batch={part}/{batch_total}"));
    }

    emit_progress(
        app,
        run_id,
        "parts",
        "模型解析并输出章节列表…",
        None,
        false,
    );

    // Phase 2: one chapter per list part; slim history (keep init, drop bulky list JSON).
    let init_message_count = messages.len();
    let chapter_graphs = collect_chapter_list(
        settings,
        &messages[..init_message_count],
        unit_count,
        app,
        run_id,
        &mut warnings,
    )?;
    if chapter_graphs.is_empty() {
        return Err("no_chapter_list".into());
    }

    emit_progress(app, run_id, "parts", "App 合并章节列表…", None, false);
    logutil::info(&format!(
        "llm_app_stitch_begin chapters={}",
        chapter_graphs.len()
    ));
    let mut draft = stitch_graph_parts(&chapter_graphs)?;
    normalize_graph(&mut draft);
    logutil::info("llm_app_stitch_ok");

    let soft = soft_validate_graph(draft)?;
    draft = soft.graph;
    let mut issues = soft.issues;
    for issue in &issues {
        warnings.push(format!("soft:{}:{}", issue.kind, issue.detail));
    }

    // Phase 3: draw first (frontend applies draft graph immediately).
    emit_progress(
        app,
        run_id,
        "draft",
        if issues.is_empty() {
            "草稿图已就绪"
        } else {
            "草稿图已就绪 · 后台修补中…"
        },
        Some(&draft),
        !issues.is_empty(),
    );

    // Phase 4: model repair runs after draft is already drawable.
    if !issues.is_empty() {
        emit_progress(
            app,
            run_id,
            "repairing",
            "逻辑存在漏洞，模型正在后台修正…",
            Some(&draft),
            true,
        );
        match repair_graph_once(settings, &draft, &issues) {
            Ok(patched) => {
                let soft2 = soft_validate_graph(patched)?;
                draft = soft2.graph;
                if soft2.issues.is_empty() {
                    logutil::info("llm_repair_ok");
                } else {
                    warnings.push(format!("repair_residual:{}", soft2.issues.len()));
                    for issue in &soft2.issues {
                        warnings.push(format!("soft2:{}:{}", issue.kind, issue.detail));
                    }
                }
                issues = soft2.issues;
                emit_progress(
                    app,
                    run_id,
                    "draft",
                    "后台修补完成，图已更新",
                    Some(&draft),
                    false,
                );
            }
            Err(err) => {
                logutil::error(&format!("llm_repair_fail err={err}"));
                warnings.push(format!("repair_failed:{err}"));
            }
        }
    }

    if issues.is_empty() {
        if let Err(err) = validate_graph(&draft) {
            logutil::error(&format!("graph_final_validate_fail err={err}"));
            warnings.push(format!("final_validate:{err}"));
        }
    }

    let noisy = warnings.iter().any(|w| {
        w.starts_with("soft") || w.starts_with("repair") || w.starts_with("final_validate")
    });
    emit_progress(
        app,
        run_id,
        "done",
        if noisy {
            "解析完成（含警告）"
        } else {
            "解析完成"
        },
        Some(&draft),
        false,
    );
    Ok((draft, unit_count, warnings))
}

fn collect_chapter_list(
    settings: &AppSettings,
    init_messages: &[Value],
    expected_units: usize,
    app: Option<&AppHandle>,
    run_id: i64,
    warnings: &mut Vec<String>,
) -> Result<Vec<Value>, String> {
    let max_rounds = expected_units
        .saturating_add(LIST_PARTS_SLACK)
        .max(MAX_GRAPH_PARTS_FALLBACK);
    let mut chapters: Vec<Value> = Vec::new();
    let mut expect_continue = false;
    let mut pending_user = format!(
        "INIT COMPLETE. All source batches above are the full corpus (~{expected_units} chapter/section units).\nNow output the CHAPTER LIST.\nHard rule: chapters[] must contain EXACTLY ONE chapter object in this reply.\nDo NOT shorten explain. Keep explain as complete as the source requires.\nUse part=1, done=false unless the whole work fits in that one chapter.\nLanguage for human-readable fields: {}.\nReturn that single-chapter JSON now.",
        language_label(&settings.ui_locale)
    );

    for round in 1..=max_rounds {
        emit_progress(
            app,
            run_id,
            "parts",
            &format!("章节列表 · 第 {round} 章段（已收 {}）", chapters.len()),
            None,
            false,
        );
        let messages = list_request_messages(init_messages, &chapters, &pending_user);
        let raw = chat_completion_messages(settings, &messages, GRAPH_TIMEOUT_SECS)?;

        match extract_json_object(&raw) {
            Ok(value) => {
                let (mut batch, done) = take_chapter_batch(value);
                if batch.is_empty() && chapters.is_empty() {
                    return Err("chapter_list_empty_part".into());
                }
                if batch.len() > 1 {
                    warnings.push(format!("list_part_multi_chapter:{}", batch.len()));
                    logutil::warn(&format!(
                        "llm_list_multi_chapter round={round} count={}",
                        batch.len()
                    ));
                    batch.truncate(1);
                }
                let added = batch.len();
                chapters.extend(batch);
                logutil::info(&format!(
                    "llm_list_part_ok round={round} added={added} total={}",
                    chapters.len()
                ));
                if done || chapters.len() >= expected_units {
                    break;
                }
                expect_continue = true;
                pending_user = continue_one_chapter_prompt(&chapters, round + 1, expected_units);
            }
            Err(err) => {
                logutil::error(&format!("llm_list_part_fail round={round} err={err}"));
                if json_looks_truncated(&raw) {
                    logutil::warn(&format!("llm_list_truncated round={round}"));
                    if let Some(one) = salvage_one_chapter(&raw) {
                        logutil::info(&format!("llm_list_salvage round={round}"));
                        warnings.push("list_salvage_truncated".into());
                        chapters.push(one);
                        if chapters.len() >= expected_units {
                            break;
                        }
                        expect_continue = true;
                        pending_user =
                            continue_one_chapter_prompt(&chapters, round + 1, expected_units);
                        continue;
                    }
                    expect_continue = true;
                    pending_user = format!(
                        "Your previous list reply was truncated mid-JSON. Discard it.\nOutput EXACTLY ONE complete chapter in chapters[].\nDo NOT shorten explain; emit only one chapter.\npart={} done=false unless finished.\nAccepted chapter_key values:\n{}\n",
                        chapters.len() + 1,
                        chapter_keys_csv(&chapters)
                    );
                    continue;
                }
                if chapters.is_empty() && round == 1 {
                    pending_user = format!(
                        "Your previous list output failed validation: {err}\nFix and return corrected JSON with EXACTLY ONE chapter in chapters[]. Do not shorten explain."
                    );
                    continue;
                }
                if chapters.is_empty() {
                    return Err(err);
                }
                warnings.push(format!("list_part_stop:{err}"));
                break;
            }
        }
    }

    if chapters.is_empty() {
        return Err("no_chapter_list".into());
    }
    if expect_continue && chapters.len() < expected_units {
        logutil::warn(&format!(
            "llm_list_incomplete got={} expected={}",
            chapters.len(),
            expected_units
        ));
        warnings.push(format!(
            "list_parts_incomplete:{}/{}",
            chapters.len(),
            expected_units
        ));
    }
    Ok(chapters)
}

/// Init turns + compact progress receipt (no bulky accepted JSON) + next user turn.
fn list_request_messages(
    init_messages: &[Value],
    chapters: &[Value],
    pending_user: &str,
) -> Vec<Value> {
    let mut messages = init_messages.to_vec();
    if !chapters.is_empty() {
        let (keys, node_ids) = chapter_progress_csv(chapters);
        messages.push(json!({
            "role": "user",
            "content": format!(
                "Progress receipt (do not resend these chapters).\nAccepted chapter_key ({count}): {keys}\nNode ids: {node_ids}\nContinue with EXACTLY ONE new chapter. Do not shorten explain.",
                count = chapters.len()
            )
        }));
        messages.push(json!({
            "role": "assistant",
            "content": "ACK progress. Next reply will contain exactly one new chapter."
        }));
    }
    messages.push(json!({ "role": "user", "content": pending_user }));
    messages
}

fn continue_one_chapter_prompt(
    chapters: &[Value],
    part: usize,
    expected_units: usize,
) -> String {
    format!(
        "Continue the chapter list.\nHard rule: chapters[] must contain EXACTLY ONE new chapter.\nDo NOT shorten explain.\nSet part={part}. done=true only when all ~{expected_units} units are covered (accepted: {}).\nAccepted chapter_key values:\n{}\n",
        chapters.len(),
        chapter_keys_csv(chapters)
    )
}

fn chapter_keys_csv(chapters: &[Value]) -> String {
    chapter_progress_csv(chapters).0
}

fn chapter_progress_csv(chapters: &[Value]) -> (String, String) {
    let mut keys = Vec::new();
    let mut ids = Vec::new();
    for (i, ch) in chapters.iter().enumerate() {
        if let Some(key) = ch.get("chapter_key").and_then(|v| v.as_str()) {
            keys.push(key.to_string());
        } else if let Some(id) = ch
            .get("modules")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|m| m.get("id"))
            .and_then(|v| v.as_str())
        {
            keys.push(id.to_string());
        } else {
            keys.push(format!("chapter_{}", i + 1));
        }
        if let Some(arr) = ch.get("nodes").and_then(|v| v.as_array()) {
            for n in arr {
                if ids.len() >= 120 {
                    ids.push("…".into());
                    break;
                }
                if let Some(id) = n.get("id").and_then(|v| v.as_str()) {
                    ids.push(id.to_string());
                }
            }
        }
    }
    let keys = if keys.is_empty() {
        "(none)".into()
    } else {
        keys.join(", ")
    };
    let ids = if ids.is_empty() {
        "(none)".into()
    } else {
        ids.join(", ")
    };
    (keys, ids)
}

fn take_chapter_batch(value: Value) -> (Vec<Value>, bool) {
    let done = value
        .get("done")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| {
            value.get("part").is_none() && value.get("chapters").and_then(|v| v.as_array()).is_none()
        });

    if let Some(arr) = value.get("chapters").and_then(|v| v.as_array()) {
        let meta = value.get("meta").cloned();
        let mut chapters = Vec::new();
        for (i, ch) in arr.iter().enumerate() {
            let mut graph = ch.clone();
            if i == 0 {
                if let (Some(m), Some(obj)) = (meta.as_ref(), graph.as_object_mut()) {
                    obj.entry("meta".to_string()).or_insert_with(|| m.clone());
                }
            }
            if graph.get("nodes").is_some() || graph.get("modules").is_some() {
                chapters.push(graph);
            }
        }
        if !chapters.is_empty() {
            return (chapters, done);
        }
    }

    if let Some(arr) = value.as_array() {
        let chapters = arr
            .iter()
            .filter(|v| v.get("nodes").is_some() || v.get("modules").is_some())
            .cloned()
            .collect();
        return (chapters, true);
    }

    let mut one = value;
    if let Some(obj) = one.as_object_mut() {
        obj.remove("part");
        obj.remove("done");
        obj.remove("chapters");
    }
    if one.get("nodes").is_some() || one.get("modules").is_some() {
        (vec![one], done)
    } else {
        (Vec::new(), done)
    }
}

/// Recover the first fully-closed chapter object from a truncated list reply.
fn salvage_one_chapter(raw: &str) -> Option<Value> {
    let start = raw.find("\"chapters\"")?;
    let rest = &raw[start..];
    let bracket = rest.find('[')?;
    let mut i = 0usize;
    let bytes = rest[bracket + 1..].as_bytes();
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\n' | b'\r' | b'\t' | b',') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'{' {
        return None;
    }
    let slice = &rest[bracket + 1 + i..];
    let end = matching_brace_end(slice)?;
    let value: Value = serde_json::from_str(&slice[..=end]).ok()?;
    if value.get("nodes").is_some() || value.get("modules").is_some() {
        Some(value)
    } else {
        None
    }
}

fn matching_brace_end(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for (idx, ch) in text.char_indices() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn repair_graph_once(
    settings: &AppSettings,
    graph: &Value,
    issues: &[GraphIssue],
) -> Result<Value, String> {
    let mut system = load_repair_prompt();
    system.push_str("\n\n");
    system.push_str(&language_appendix(&settings.ui_locale));
    let mut user = format!(
        "Fix the following graph issues in ONE patch JSON.\nLanguage: {}.\n\nIssues:\n",
        language_label(&settings.ui_locale)
    );
    for (i, issue) in issues.iter().enumerate() {
        user.push_str(&format!(
            "{}. [{}] {}{}\n",
            i + 1,
            issue.kind,
            issue.detail,
            issue
                .node_id
                .as_ref()
                .map(|id| format!(" node_id={id}"))
                .unwrap_or_default()
        ));
    }
    user.push_str("\nCurrent graph JSON:\n");
    user.push_str(&serde_json::to_string(graph).unwrap_or_else(|_| "{}".into()));
    user.push_str("\n\nReturn only the patch JSON.");

    let raw = chat_completion(settings, &system, &user)?;
    let patch = extract_json_object(&raw)?;
    let mut out = graph.clone();
    apply_graph_patch(&mut out, &patch)?;
    normalize_graph(&mut out);
    Ok(out)
}

/// Lightweight model availability check (does not require saving settings first).
pub fn test_connection(settings: &AppSettings) -> Result<String, String> {
    let reply = chat_completion_timeout(
        settings,
        "You are a connectivity probe. Reply with exactly: ok",
        "ping",
        PROBE_TIMEOUT_SECS,
    )?;
    let snippet: String = reply.chars().take(120).collect();
    Ok(format!(
        "ok · model={} · reply={}",
        settings.model,
        snippet.trim()
    ))
}

fn load_term_prompt() -> String {
    let candidates = [
        std::path::PathBuf::from("prompts/term_explain.txt"),
        std::path::PathBuf::from("../prompts/term_explain.txt"),
    ];
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return text;
        }
    }
    include_str!("../../prompts/term_explain.txt").to_string()
}

fn looks_like_graph(text: &str) -> bool {
    let trimmed = text.trim();
    (trimmed.contains("\"nodes\"") || trimmed.contains("\"modules\"")) && trimmed.contains("\"edges\"")
}

/// Explain a selected term with optional graph/document context.
pub fn explain_term(settings: &AppSettings, term: &str, context: &str) -> Result<String, String> {
    let term = term.trim();
    if term.is_empty() {
        return Err("term_empty".into());
    }
    let mut system = load_term_prompt();
    system.push_str(&format!(
        "\n\nWrite the explanation in {}.\n",
        language_label(&settings.ui_locale)
    ));
    let user_prompt = settings.agent_prompt.trim();
    if !user_prompt.is_empty() {
        system.push_str(
            "\n\n--- User notes (what to emphasize only; do not change the output shape) ---\n",
        );
        system.push_str(user_prompt);
    }
    system.push_str(
        "\n\nOutput lock: Markdown explanation of the selected term only. No JSON object, no graph, no modules, nodes, or edges. Markdown links to real http or https pages are allowed.\n",
    );
    let mut user = format!("Term:\n{term}\n");
    if !context.trim().is_empty() {
        user.push_str("\nContext:\n");
        user.push_str(context.trim());
        user.push('\n');
    }
    user.push_str(&format!(
        "\nExplain the term now in {}.",
        language_label(&settings.ui_locale)
    ));
    let first = chat_completion(settings, &system, &user)?;
    if !looks_like_graph(&first) {
        return Ok(first);
    }
    logutil::info("term_explain_rejected_graph");
    let retry = format!(
        "{user}\nYour previous reply was a graph JSON. Explain the term in Markdown prose. Do not return JSON."
    );
    chat_completion(settings, &system, &retry)
}

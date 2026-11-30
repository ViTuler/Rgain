use crate::logutil;
use serde_json::{json, Value};

/// Fill fields the model often omits. Structural gaps stay for validate_graph.
pub fn normalize_graph(value: &mut Value) {
    let Some(nodes) = value.get_mut("nodes").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for (index, node) in nodes.iter_mut().enumerate() {
        let Some(obj) = node.as_object_mut() else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match obj.get("axis_order").cloned() {
            Some(v) if v.as_i64().is_some() => {}
            Some(v) if v.as_f64().is_some() => {
                let n = v.as_f64().unwrap_or(index as f64).round() as i64;
                obj.insert("axis_order".into(), json!(n));
            }
            Some(v) if v.as_str().and_then(|s| s.trim().parse::<i64>().ok()).is_some() => {
                let n = v.as_str().unwrap_or("").trim().parse::<i64>().unwrap_or(index as i64);
                obj.insert("axis_order".into(), json!(n));
            }
            _ => {
                obj.insert("axis_order".into(), json!(index as i64));
                if !id.is_empty() {
                    logutil::warn(&format!("graph_fill_axis_order id={id} order={index}"));
                }
            }
        }
    }
}

pub fn validate_graph(value: &Value) -> Result<(), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "graph_must_be_object".to_string())?;

    let meta = obj
        .get("meta")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "missing_meta".to_string())?;
    for key in ["title", "axis", "summary"] {
        if meta.get(key).and_then(|v| v.as_str()).is_none() {
            return Err(format!("meta.{key}_required"));
        }
    }
    let axis = meta.get("axis").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(axis, "time" | "logic" | "story") {
        return Err("meta.axis_invalid".into());
    }

    let modules = obj
        .get("modules")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing_modules".to_string())?;
    if modules.is_empty() {
        return Err("modules_empty".into());
    }
    let mut module_ids = std::collections::HashSet::new();
    for m in modules {
        let id = m
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "module.id_required".to_string())?;
        if m.get("name").and_then(|v| v.as_str()).is_none() {
            return Err("module.name_required".into());
        }
        module_ids.insert(id.to_string());
    }

    let nodes = obj
        .get("nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing_nodes".to_string())?;
    if nodes.is_empty() {
        return Err("nodes_empty".into());
    }
    let mut node_ids = std::collections::HashSet::new();
    for n in nodes {
        let id = n
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "node.id_required".to_string())?;
        let kind = n.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(kind, "trunk" | "branch") {
            return Err(format!("node.kind_invalid:{id}"));
        }
        if n.get("label").and_then(|v| v.as_str()).is_none() {
            return Err(format!("node.label_required:{id}"));
        }
        if n.get("explain").and_then(|v| v.as_str()).is_none() {
            return Err(format!("node.explain_required:{id}"));
        }
        if n.get("axis_order").and_then(|v| v.as_i64()).is_none()
            && n.get("axis_order").and_then(|v| v.as_f64()).is_none()
        {
            return Err(format!("node.axis_order_required:{id}"));
        }
        let module_id = n
            .get("module_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("node.module_id_required:{id}"))?;
        if !module_ids.contains(module_id) {
            return Err(format!("node.module_id_unknown:{module_id}"));
        }
        if let Some(shared) = n.get("shared") {
            if !shared.is_boolean() {
                return Err(format!("node.shared_invalid:{id}"));
            }
        }
        if let Some(story) = n.get("story") {
            let story = story
                .as_object()
                .ok_or_else(|| format!("node.story_invalid:{id}"))?;
            for key in ["time", "place", "impact"] {
                if let Some(value) = story.get(key) {
                    if !value.is_string() {
                        return Err(format!("node.story.{key}_invalid:{id}"));
                    }
                }
            }
            if let Some(actors) = story.get("actors") {
                let ok = actors
                    .as_array()
                    .is_some_and(|arr| arr.iter().all(|a| a.is_string()));
                if !ok {
                    return Err(format!("node.story.actors_invalid:{id}"));
                }
            }
        }
        node_ids.insert(id.to_string());
    }

    for n in nodes {
        let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(parent_id) = n.get("parent_id").and_then(|v| v.as_str()) {
            if !parent_id.is_empty() && !node_ids.contains(parent_id) {
                return Err(format!("node.parent_unknown:{id}->{parent_id}"));
            }
        }
    }

    if let Some(edges) = obj.get("edges").and_then(|v| v.as_array()) {
        for e in edges {
            let from = e
                .get("from")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "edge.from_required".to_string())?;
            let to = e
                .get("to")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "edge.to_required".to_string())?;
            if !node_ids.contains(from) || !node_ids.contains(to) {
                return Err(format!("edge.endpoint_unknown:{from}->{to}"));
            }
        }
    } else {
        return Err("missing_edges".into());
    }

    Ok(())
}

pub const FIX_LABEL: &str = "[待修正]";
pub const FIX_MODULE_ID: &str = "m_fix";

#[derive(Debug, Clone)]
pub struct GraphIssue {
    pub kind: String,
    pub detail: String,
    pub node_id: Option<String>,
}

#[derive(Debug)]
pub struct SoftValidateResult {
    pub graph: Value,
    pub issues: Vec<GraphIssue>,
}

fn placeholder_node(id: &str, module_id: &str, reason: &str, axis_order: i64) -> Value {
    json!({
        "id": id,
        "label": FIX_LABEL,
        "module_id": module_id,
        "axis_order": axis_order,
        "kind": "branch",
        "parent_id": Value::Null,
        "explain": format!("占位节点：{reason}。等待模型修正。"),
        "source_refs": []
    })
}

fn ensure_fix_module(modules: &mut Vec<Value>) -> String {
    for m in modules.iter() {
        if m.get("id").and_then(|v| v.as_str()) == Some(FIX_MODULE_ID) {
            return FIX_MODULE_ID.to_string();
        }
    }
    if let Some(id) = modules
        .first()
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
    {
        return id.to_string();
    }
    modules.push(json!({
        "id": FIX_MODULE_ID,
        "name": "待修正"
    }));
    FIX_MODULE_ID.to_string()
}

/// Soft-validate: keep a drawable graph by replacing bad nodes / missing refs with placeholders.
/// Hard-fails only when meta/modules/nodes are structurally absent.
pub fn soft_validate_graph(mut value: Value) -> Result<SoftValidateResult, String> {
    normalize_graph(&mut value);
    let obj = value
        .as_object_mut()
        .ok_or_else(|| "graph_must_be_object".to_string())?;

    let meta = obj
        .get("meta")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "missing_meta".to_string())?;
    for key in ["title", "axis", "summary"] {
        if meta.get(key).and_then(|v| v.as_str()).is_none() {
            return Err(format!("meta.{key}_required"));
        }
    }
    let axis = meta.get("axis").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(axis, "time" | "logic" | "story") {
        return Err("meta.axis_invalid".into());
    }

    let mut modules = obj
        .get("modules")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| "missing_modules".to_string())?;
    if modules.is_empty() {
        return Err("modules_empty".into());
    }
    let mut module_ids: std::collections::HashSet<String> = modules
        .iter()
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let fix_module = ensure_fix_module(&mut modules);
    module_ids.insert(fix_module.clone());

    let raw_nodes = obj
        .get("nodes")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| "missing_nodes".to_string())?;
    if raw_nodes.is_empty() {
        return Err("nodes_empty".into());
    }

    let mut issues = Vec::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut node_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut axis_fallback = 0i64;

    for n in raw_nodes {
        let Some(obj_n) = n.as_object() else {
            issues.push(GraphIssue {
                kind: "node_not_object".into(),
                detail: "node entry is not an object".into(),
                node_id: None,
            });
            continue;
        };
        let id = obj_n
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            issues.push(GraphIssue {
                kind: "node_id_missing".into(),
                detail: "node missing id".into(),
                node_id: None,
            });
            continue;
        }
        let mut bad: Option<String> = None;
        let kind = obj_n.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(kind, "trunk" | "branch") {
            bad = Some(format!("node.kind_invalid:{id}"));
        }
        if obj_n.get("label").and_then(|v| v.as_str()).is_none() {
            bad = Some(format!("node.label_required:{id}"));
        }
        if obj_n.get("explain").and_then(|v| v.as_str()).is_none() {
            bad = Some(format!("node.explain_required:{id}"));
        }
        let module_id = obj_n
            .get("module_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if module_id.is_empty() || !module_ids.contains(module_id) {
            bad = Some(format!("node.module_id_unknown:{id}"));
        }
        let order = obj_n
            .get("axis_order")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
            .unwrap_or(axis_fallback);
        axis_fallback = axis_fallback.max(order) + 1;

        if let Some(reason) = bad {
            issues.push(GraphIssue {
                kind: "node_invalid".into(),
                detail: reason.clone(),
                node_id: Some(id.clone()),
            });
            nodes.push(placeholder_node(&id, &fix_module, &reason, order));
        } else {
            nodes.push(n);
        }
        node_ids.insert(id);
    }

    // Collect missing parent_id targets, then insert placeholders.
    let mut missing_parents: Vec<(String, String)> = Vec::new();
    for node in &nodes {
        let Some(obj_n) = node.as_object() else {
            continue;
        };
        let id = obj_n
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(parent_id) = obj_n.get("parent_id").and_then(|v| v.as_str()) {
            if !parent_id.is_empty() && !node_ids.contains(parent_id) {
                missing_parents.push((id, parent_id.to_string()));
            }
        }
    }
    for (child_id, parent_id) in missing_parents {
        if node_ids.contains(&parent_id) {
            continue;
        }
        let reason = format!("node.parent_unknown:{child_id}->{parent_id}");
        issues.push(GraphIssue {
            kind: "parent_missing".into(),
            detail: reason.clone(),
            node_id: Some(parent_id.clone()),
        });
        let order = axis_fallback;
        axis_fallback += 1;
        nodes.push(placeholder_node(&parent_id, &fix_module, &reason, order));
        node_ids.insert(parent_id);
    }

    let edges_raw = obj
        .get("edges")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut clean_edges = Vec::new();
    let mut missing_endpoints: Vec<(String, String)> = Vec::new();
    for e in &edges_raw {
        let from = e.get("from").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let to = e.get("to").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if from.is_empty() || to.is_empty() {
            issues.push(GraphIssue {
                kind: "edge_endpoint_missing".into(),
                detail: "edge missing from/to".into(),
                node_id: None,
            });
            continue;
        }
        for endpoint in [&from, &to] {
            if !node_ids.contains(endpoint) {
                missing_endpoints.push((format!("{from}->{to}"), endpoint.clone()));
            }
        }
        clean_edges.push(e.clone());
    }
    for (edge_desc, endpoint) in missing_endpoints {
        if node_ids.contains(&endpoint) {
            continue;
        }
        let reason = format!("edge.endpoint_unknown:{edge_desc}");
        issues.push(GraphIssue {
            kind: "edge_endpoint_unknown".into(),
            detail: reason.clone(),
            node_id: Some(endpoint.clone()),
        });
        let order = axis_fallback;
        axis_fallback += 1;
        nodes.push(placeholder_node(&endpoint, &fix_module, &reason, order));
        node_ids.insert(endpoint);
    }

    obj.insert("modules".into(), Value::Array(modules));
    obj.insert("nodes".into(), Value::Array(nodes));
    obj.insert("edges".into(), Value::Array(clean_edges));

    Ok(SoftValidateResult {
        graph: value,
        issues,
    })
}

/// Merge part objects: arrays append with later id wins; meta from first non-empty.
pub fn stitch_graph_parts(parts: &[Value]) -> Result<Value, String> {
    if parts.is_empty() {
        return Err("stitch_empty_parts".into());
    }
    let mut meta = parts[0].get("meta").cloned().unwrap_or(json!({}));
    let mut modules: Vec<Value> = Vec::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();
    let mut open_items: Vec<Value> = Vec::new();
    let mut terms: Vec<Value> = Vec::new();
    let mut module_index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut node_index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            if let Some(m) = part.get("meta") {
                if meta.get("title").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                    meta = m.clone();
                }
            }
        }
        if let Some(arr) = part.get("modules").and_then(|v| v.as_array()) {
            for m in arr {
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if id.is_empty() {
                    continue;
                }
                if let Some(&idx) = module_index.get(&id) {
                    modules[idx] = m.clone();
                } else {
                    module_index.insert(id, modules.len());
                    modules.push(m.clone());
                }
            }
        }
        if let Some(arr) = part.get("nodes").and_then(|v| v.as_array()) {
            for n in arr {
                let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if id.is_empty() {
                    continue;
                }
                if let Some(&idx) = node_index.get(&id) {
                    nodes[idx] = n.clone();
                } else {
                    node_index.insert(id, nodes.len());
                    nodes.push(n.clone());
                }
            }
        }
        if let Some(arr) = part.get("edges").and_then(|v| v.as_array()) {
            edges.extend(arr.iter().cloned());
        }
        if let Some(arr) = part.get("open_items").and_then(|v| v.as_array()) {
            open_items.extend(arr.iter().cloned());
        }
        if let Some(arr) = part.get("terms").and_then(|v| v.as_array()) {
            terms.extend(arr.iter().cloned());
        }
    }

    if modules.is_empty() || nodes.is_empty() {
        return Err("stitch_missing_modules_or_nodes".into());
    }

    let mut out = json!({
        "meta": meta,
        "modules": modules,
        "nodes": nodes,
        "edges": edges,
    });
    if !open_items.is_empty() {
        out["open_items"] = Value::Array(open_items);
    }
    if !terms.is_empty() {
        out["terms"] = Value::Array(terms);
    }
    Ok(out)
}

/// Apply a repair patch (`nodes`/`edges`/`modules`) onto an existing graph.
pub fn apply_graph_patch(graph: &mut Value, patch: &Value) -> Result<(), String> {
    let obj = graph
        .as_object_mut()
        .ok_or_else(|| "graph_must_be_object".to_string())?;
    if let Some(arr) = patch.get("modules").and_then(|v| v.as_array()) {
        let mut modules = obj
            .get("modules")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut index: std::collections::HashMap<String, usize> = modules
            .iter()
            .enumerate()
            .filter_map(|(i, m)| m.get("id").and_then(|v| v.as_str()).map(|id| (id.to_string(), i)))
            .collect();
        for m in arr {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            if let Some(&idx) = index.get(&id) {
                modules[idx] = m.clone();
            } else {
                index.insert(id, modules.len());
                modules.push(m.clone());
            }
        }
        obj.insert("modules".into(), Value::Array(modules));
    }
    if let Some(arr) = patch.get("nodes").and_then(|v| v.as_array()) {
        let mut nodes = obj
            .get("nodes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut index: std::collections::HashMap<String, usize> = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| n.get("id").and_then(|v| v.as_str()).map(|id| (id.to_string(), i)))
            .collect();
        for n in arr {
            let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            if let Some(&idx) = index.get(&id) {
                nodes[idx] = n.clone();
            } else {
                index.insert(id, nodes.len());
                nodes.push(n.clone());
            }
        }
        obj.insert("nodes".into(), Value::Array(nodes));
    }
    if let Some(arr) = patch.get("edges").and_then(|v| v.as_array()) {
        let mut edges = obj
            .get("edges")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        edges.extend(arr.iter().cloned());
        obj.insert("edges".into(), Value::Array(edges));
    }
    Ok(())
}

pub fn extract_json_object(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    let fixed = repair_latex_json(trimmed);
    if let Some(value) = parse_json_value(&fixed) {
        if fixed != trimmed {
            logutil::info("json_repair_latex_escapes");
        }
        return Ok(value);
    }
    if fixed != trimmed {
        if let Some(value) = parse_json_value(trimmed) {
            return Ok(value);
        }
    }
    log_json_parse_failure(trimmed, &fixed);
    Err("json_parse".into())
}

/// True when the model reply was cut mid-JSON (typical max-token truncation).
pub fn json_looks_truncated(raw: &str) -> bool {
    let trimmed = raw.trim();
    let fixed = repair_latex_json(trimmed);
    let err = serde_err_detail(&fixed);
    err.contains("EOF while parsing")
}

fn parse_json_value(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    // Prefer object slice; fall back to array (chapter list replies).
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            if let Ok(value) = serde_json::from_str(&text[start..=end]) {
                return Some(value);
            }
        }
    }
    if let (Some(start), Some(end)) = (text.find('['), text.rfind(']')) {
        if end > start {
            if let Ok(value) = serde_json::from_str(&text[start..=end]) {
                return Some(value);
            }
        }
    }
    None
}

fn truncate_for_log(text: &str, max_chars: usize) -> String {
    let cleaned = text.replace('\r', "\\r").replace('\n', "\\n");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_chars {
        return cleaned;
    }
    chars.into_iter().take(max_chars).collect::<String>() + "…"
}

fn tail_for_log(text: &str, max_chars: usize) -> String {
    let cleaned = text.replace('\r', "\\r").replace('\n', "\\n");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_chars {
        return String::new();
    }
    chars[chars.len() - max_chars..].iter().collect()
}

fn serde_err_detail(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(_) => "ok".into(),
        Err(err) => err.to_string(),
    }
}

fn log_json_parse_failure(trimmed: &str, fixed: &str) {
    let brace = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if end > start => {
            let slice = &trimmed[start..=end];
            format!(
                "brace={start}..{end} slice_chars={} slice_serde={}",
                slice.chars().count(),
                serde_err_detail(slice)
            )
        }
        _ => "brace=missing".into(),
    };
    let head = truncate_for_log(trimmed, 500);
    let tail = tail_for_log(trimmed, 240);
    logutil::error(&format!(
        "json_parse detail chars={} latex_repaired={} full_serde={} {brace} head={head}",
        trimmed.chars().count(),
        fixed != trimmed,
        serde_err_detail(fixed),
    ));
    if !tail.is_empty() {
        logutil::error(&format!("json_parse tail={tail}"));
    }
}

/// Models write `\frac` inside JSON strings. `\f` `\b` `\t` `\r` are also JSON
/// escapes, and `\sum` is not a valid escape at all, so the command is lost
/// before the formula reaches KaTeX. Double those backslashes first.
fn repair_latex_json(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if !in_string {
            out.push(ch);
            if ch == '"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            out.push(ch);
            in_string = false;
            i += 1;
            continue;
        }
        if ch != '\\' {
            out.push(ch);
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() {
            out.push('\\');
            out.push('\\');
            break;
        }
        let next = chars[i + 1];
        match next {
            '"' | '\\' | '/' => {
                out.push('\\');
                out.push(next);
                i += 2;
            }
            'u' if is_json_unicode(&chars, i + 2) => {
                out.push('\\');
                out.push('u');
                for offset in 0..4 {
                    out.push(chars[i + 2 + offset]);
                }
                i += 6;
            }
            'n' => {
                let word = ascii_letters(&chars, i + 1);
                if is_latex_n_command(&word) {
                    out.push('\\');
                    out.push('\\');
                    i += 1;
                } else {
                    out.push('\\');
                    out.push('n');
                    i += 2;
                }
            }
            'b' | 'f' | 'r' | 't' => {
                let word = ascii_letters(&chars, i + 1);
                if word.len() > 1 {
                    out.push('\\');
                    out.push('\\');
                    i += 1;
                } else {
                    out.push('\\');
                    out.push(next);
                    i += 2;
                }
            }
            _ => {
                out.push('\\');
                out.push('\\');
                i += 1;
            }
        }
    }
    out
}

fn is_json_unicode(chars: &[char], start: usize) -> bool {
    if start + 4 > chars.len() {
        return false;
    }
    chars[start..start + 4]
        .iter()
        .all(|ch| ch.is_ascii_hexdigit())
}

fn ascii_letters(chars: &[char], start: usize) -> String {
    chars[start..]
        .iter()
        .take_while(|ch| ch.is_ascii_alphabetic())
        .collect()
}

fn is_latex_n_command(word: &str) -> bool {
    matches!(
        word,
        "nabla"
            | "napprox"
            | "ncong"
            | "ne"
            | "neq"
            | "nexists"
            | "newline"
            | "ngeq"
            | "ngeqslant"
            | "ngtr"
            | "ni"
            | "nLeftarrow"
            | "nLeftrightarrow"
            | "nRightarrow"
            | "nVDash"
            | "nVdash"
            | "nleftarrow"
            | "nleftrightarrow"
            | "nleq"
            | "nleqslant"
            | "nless"
            | "nmid"
            | "not"
            | "notin"
            | "nparallel"
            | "nprec"
            | "npreceq"
            | "nrightarrow"
            | "nshortmid"
            | "nsim"
            | "nsubseteq"
            | "nsubseteqq"
            | "nsucc"
            | "nsucceq"
            | "nsupseteq"
            | "nsupseteqq"
            | "ntriangleleft"
            | "ntriangleright"
            | "nu"
            | "nvDash"
            | "nvdash"
    )
}

#[cfg(test)]
mod tests {
    use super::extract_json_object;

    #[test]
    fn keeps_latex_commands_in_json_strings() {
        let raw = r#"{"explain":"P(H\mid E)=\frac{P(H)\,P(E\mid H)}{\sum_i P(H_i)} \nabla \theta \times \beta \right"}"#;
        let value = extract_json_object(raw).expect("parse");
        let explain = value["explain"].as_str().unwrap();
        assert!(explain.contains(r"\mid"), "{explain}");
        assert!(explain.contains(r"\frac"), "{explain}");
        assert!(explain.contains(r"\sum"), "{explain}");
        assert!(explain.contains(r"\nabla"), "{explain}");
        assert!(explain.contains(r"\theta"), "{explain}");
        assert!(explain.contains(r"\times"), "{explain}");
        assert!(explain.contains(r"\beta"), "{explain}");
        assert!(explain.contains(r"\right"), "{explain}");
        assert!(!explain.contains('\u{000c}'), "{explain}");
    }

    #[test]
    fn keeps_already_escaped_latex_and_real_newlines() {
        let raw = r#"{"explain":"line\n next \\sum_i"}"#;
        let value = extract_json_object(raw).expect("parse");
        let explain = value["explain"].as_str().unwrap();
        assert_eq!(explain, "line\n next \\sum_i");
    }
}

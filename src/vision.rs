//! Image content labeling through any OpenAI-compatible vision endpoint
//! (`POST {base}/v1/chat/completions`, e.g. Ollama, LM Studio, vLLM, LocalAI).
//!
//! Only a small JPEG preview (default 512 px) is sent, never the original file.
//! Labels are stored in `ai_labels` and used by `{ai_label}` and the `ai_label` rule field.

use anyhow::{Context, Result};
use base64::Engine;
use rusqlite::params;
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

use crate::database::Database;
use crate::jobs::{now_secs, JobCtx};
use crate::settings::AiSettings;

#[derive(Debug, Clone, Serialize)]
pub struct AiLabel {
    pub label: String,
    pub tags: Vec<String>,
    pub description: String,
    pub raw: String,
}

pub fn endpoint_url(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/chat/completions") {
        b.to_string()
    } else if b.ends_with("/v1") {
        format!("{}/chat/completions", b)
    } else {
        format!("{}/v1/chat/completions", b)
    }
}

fn build_prompt(ai: &AiSettings) -> String {
    let cats = ai.categories.join(", ");
    let mut p = format!(
        "You sort a family photo library. Look at the photo and classify it into exactly ONE of these categories: {}.\n\
         Reply with JSON only, no other text, in this form: \
         {{\"category\": \"<one of the categories>\", \"tags\": [\"up to 5 short tags\"], \"description\": \"<one short sentence>\"}}",
        cats
    );
    if !ai.prompt_extra.trim().is_empty() {
        p.push_str("\n");
        p.push_str(ai.prompt_extra.trim());
    }
    p
}

/// Pick the configured category matching the model's answer (case-insensitive).
fn normalize_label(ai: &AiSettings, answer: &str) -> String {
    let a = answer.trim().trim_matches('"').trim();
    if let Some(c) = ai.categories.iter().find(|c| c.eq_ignore_ascii_case(a)) {
        return c.clone();
    }
    if let Some(c) = ai.categories.iter().find(|c| a.to_lowercase().contains(&c.to_lowercase())) {
        return c.clone();
    }
    ai.categories
        .iter()
        .find(|c| c.eq_ignore_ascii_case("other"))
        .cloned()
        .unwrap_or_else(|| crate::paths::sanitize_component(a))
}

pub fn parse_answer(ai: &AiSettings, content: &str) -> AiLabel {
    let json = match (content.find('{'), content.rfind('}')) {
        (Some(a), Some(b)) if b > a => serde_json::from_str::<serde_json::Value>(&content[a..=b]).ok(),
        _ => None,
    };
    match json {
        Some(v) => AiLabel {
            label: normalize_label(ai, v["category"].as_str().unwrap_or("")),
            tags: v["tags"]
                .as_array()
                .map(|a| a.iter().filter_map(|t| t.as_str().map(|s| s.to_string())).take(8).collect())
                .unwrap_or_default(),
            description: v["description"].as_str().unwrap_or("").chars().take(300).collect(),
            raw: content.chars().take(500).collect(),
        },
        None => AiLabel {
            label: normalize_label(ai, content.lines().next().unwrap_or("")),
            tags: Vec::new(),
            description: String::new(),
            raw: content.chars().take(500).collect(),
        },
    }
}

/// Send one JPEG preview to the endpoint and parse the label.
pub fn classify_jpeg(ai: &AiSettings, jpeg: &[u8]) -> Result<AiLabel> {
    if ai.base_url.trim().is_empty() || ai.model.trim().is_empty() {
        anyhow::bail!("Set the AI endpoint URL and model first");
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let body = serde_json::json!({
        "model": ai.model,
        "temperature": 0,
        "max_tokens": ai.max_tokens.max(32),
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": build_prompt(ai) },
                { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{}", b64) } }
            ]
        }]
    });
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(ai.timeout_secs.clamp(5, 600)))
        .build();
    let mut req = agent.post(&endpoint_url(&ai.base_url)).set("Content-Type", "application/json");
    if !ai.api_key.trim().is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", ai.api_key.trim()));
    }
    let resp: serde_json::Value = match req.send_json(body) {
        Ok(r) => r.into_json().context("AI endpoint returned invalid JSON")?,
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            anyhow::bail!("AI endpoint returned HTTP {}: {}", code, text.chars().take(300).collect::<String>());
        }
        Err(e) => anyhow::bail!("AI endpoint unreachable: {}", e),
    };
    let content = resp["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| {
            // Some servers return content as an array of parts.
            resp["choices"][0]["message"]["content"].as_array().map(|parts| {
                parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" ")
            })
        })
        .ok_or_else(|| anyhow::anyhow!("AI endpoint response has no message content"))?;
    Ok(parse_answer(ai, &content))
}

pub fn label_file(db: &Database, ai: &AiSettings, path: &str) -> Result<AiLabel> {
    let rec = db
        .get_photo_by_path(path)?
        .ok_or_else(|| anyhow::anyhow!("not in the catalog: {}", path))?;
    let jpeg = crate::thumbs::render(
        Path::new(path),
        rec.format_category.as_str(),
        db.get_orientation(path),
        ai.image_max_dim,
    )?;
    let label = classify_jpeg(ai, &jpeg)?;
    db.conn().execute(
        "INSERT INTO ai_labels (path, label, tags, description, model, labeled_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(path) DO UPDATE SET label = excluded.label, tags = excluded.tags,
             description = excluded.description, model = excluded.model, labeled_at = excluded.labeled_at",
        params![path, label.label, label.tags.join(", "), label.description, ai.model, now_secs()],
    )?;
    Ok(label)
}

/// Label every photo under `roots` that has no label yet (optionally re-label all).
pub fn label_job(db_path: &Path, ai: &AiSettings, roots: &[String], relabel: bool, limit: Option<usize>, ctx: &JobCtx) -> Result<serde_json::Value> {
    if !ai.enabled {
        anyhow::bail!("AI labeling is disabled in Settings");
    }
    let db = Database::open(db_path)?;
    let paths: Vec<String> = {
        let mut stmt = db.conn().prepare(
            "SELECT i.path FROM images i LEFT JOIN ai_labels a ON a.path = i.path
             WHERE (?1 OR a.path IS NULL) ORDER BY i.path",
        )?;
        let it = stmt.query_map(params![relabel], |r| r.get::<_, String>(0))?;
        it.filter_map(|r| r.ok())
            .filter(|p| roots.is_empty() || roots.iter().any(|r| p.starts_with(&format!("{}/", r.trim_end_matches('/')))))
            .take(limit.unwrap_or(usize::MAX))
            .collect()
    };
    ctx.set_phase("AI labeling");
    ctx.set_total(paths.len() as u64);
    let (mut ok, mut failed) = (0u64, 0u64);
    let mut consecutive_fail = 0;
    let mut last_error = String::new();
    for p in paths {
        if ctx.cancelled() {
            break;
        }
        ctx.set_current(&p);
        match label_file(&db, ai, &p) {
            Ok(_) => {
                ok += 1;
                consecutive_fail = 0;
            }
            Err(e) => {
                failed += 1;
                consecutive_fail += 1;
                last_error = format!("{:#}", e);
                ctx.inc_error();
                if consecutive_fail >= 10 {
                    anyhow::bail!("Stopped after 10 consecutive AI errors. Last: {}", last_error);
                }
            }
        }
        ctx.inc_done();
    }
    Ok(serde_json::json!({ "labeled": ok, "failed": failed, "last_error": last_error }))
}

pub fn label_counts(db: &Database) -> Result<Vec<serde_json::Value>> {
    let mut stmt = db.conn().prepare("SELECT label, COUNT(*) FROM ai_labels GROUP BY label ORDER BY COUNT(*) DESC")?;
    let it = stmt.query_map([], |r| Ok(serde_json::json!({ "label": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)? })))?;
    Ok(it.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_parsing() {
        assert_eq!(endpoint_url("http://h:11434"), "http://h:11434/v1/chat/completions");
        assert_eq!(endpoint_url("http://h:11434/v1/"), "http://h:11434/v1/chat/completions");
        let ai = AiSettings::default();
        let l = parse_answer(&ai, "Sure! {\"category\": \"pets\", \"tags\": [\"dog\"], \"description\": \"A dog.\"}");
        assert_eq!(l.label, "Pets");
        assert_eq!(l.tags, vec!["dog"]);
        assert_eq!(parse_answer(&ai, "garbage").label, "Other");
    }
}

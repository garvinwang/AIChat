//! Port of document parsing / chunking from apps/ai-engine/app/rag_and_docs.py and the
//! /v1/documents/parse + /v1/documents/chunk endpoints in main.py (task 3.5).

use crate::ai_gateway::ProviderGateway;
use crate::util::{py_round_ndigits, py_to_f64_opt};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use fancy_regex::Regex;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{json, Map, Value};
use std::io::{Cursor, Read};
use std::sync::OnceLock;
use std::time::Instant;

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars().skip(start).take(end.saturating_sub(start)).collect()
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn split_by_regex(text: &str, re: &Regex) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut last = 0usize;
    for cap in re.captures_iter(text).flatten() {
        let Some(m) = cap.get(0) else { continue };
        if m.start() < last {
            continue;
        }
        out.push(text[last..m.start()].to_string());
        last = m.end();
    }
    out.push(text[last..].to_string());
    out
}

// ---------------- document bytes parsing ----------------

fn parse_docx_text(raw: &[u8]) -> Result<String, String> {
    let reader = Cursor::new(raw);
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| e.to_string())?;
    let mut xml = String::new();
    {
        let mut file = archive
            .by_name("word/document.xml")
            .map_err(|e| e.to_string())?;
        let mut buf: Vec<u8> = Vec::new();
        file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        xml = String::from_utf8(buf).map_err(|e| e.to_string())?;
    }
    let mut reader = Reader::from_str(&xml);
    reader.trim_text(false);
    let mut buf = Vec::new();
    let mut paragraphs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut tbl_depth: i32 = 0;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let n = name.as_ref();
                if n == b"w:tbl" {
                    tbl_depth += 1;
                } else if n == b"w:p" {
                    if tbl_depth == 0 {
                        in_p = true;
                        cur.clear();
                    }
                } else if n == b"w:t" && in_p && tbl_depth == 0 {
                    in_t = true;
                } else if n == b"w:tab" && in_p && tbl_depth == 0 {
                    cur.push('\t');
                } else if (n == b"w:br" || n == b"w:cr") && in_p && tbl_depth == 0 {
                    cur.push('\n');
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                let n = name.as_ref();
                if (n == b"w:br" || n == b"w:cr") && in_p && tbl_depth == 0 {
                    cur.push('\n');
                } else if n == b"w:tab" && in_p && tbl_depth == 0 {
                    cur.push('\t');
                }
            }
            Ok(Event::Text(e)) => {
                if in_t && in_p && tbl_depth == 0 {
                    if let Ok(t) = e.unescape() {
                        cur.push_str(&t);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_t && in_p && tbl_depth == 0 {
                    if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                        cur.push_str(t);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let n = name.as_ref();
                if n == b"w:tbl" && tbl_depth > 0 {
                    tbl_depth -= 1;
                } else if n == b"w:t" {
                    in_t = false;
                } else if n == b"w:p" && in_p && tbl_depth == 0 {
                    in_p = false;
                    let text = cur.replace('\0', "");
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        paragraphs.push(trimmed.to_string());
                    }
                    cur.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
        buf.clear();
    }
    Ok(paragraphs.join("\n\n"))
}

pub fn parse_document_bytes(filename: &str, content_b64: &str) -> Result<String, String> {
    let raw = STANDARD
        .decode(content_b64.trim())
        .map_err(|e| e.to_string())?;
    let lower = filename.to_lowercase();
    let ext = if let Some(idx) = lower.rfind('.') {
        lower[idx + 1..].to_string()
    } else {
        "txt".to_string()
    };
    if ext == "pdf" {
        let pages = pdf_extract::extract_text_from_mem_by_pages(&raw).map_err(|e| {
            let msg = e.to_string();
            if msg.to_lowercase().contains("encrypt") || msg.to_lowercase().contains("password") {
                "PDF 文件受密码保护，无法直接提取文本".to_string()
            } else {
                msg
            }
        })?;
        let cleaned: Vec<String> = pages
            .into_iter()
            .map(|p| p.replace('\0', ""))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        return Ok(cleaned.join("\n\n"));
    }
    if ext == "docx" {
        return parse_docx_text(&raw);
    }
    match std::str::from_utf8(&raw) {
        Ok(s) => Ok(s.replace('\0', "")),
        Err(_) => Ok(decode_gb18030_ignore(&raw).replace('\0', "")),
    }
}


/// Decode GB18030 dropping malformed byte sequences (Python `errors="ignore"`).
fn decode_gb18030_ignore(raw: &[u8]) -> String {
    let mut decoder = encoding_rs::GB18030.new_decoder_without_bom_handling();
    let mut out = String::new();
    let mut src: &[u8] = raw;
    loop {
        let need = decoder
            .max_utf8_buffer_length_without_replacement(src.len())
            .unwrap_or(src.len() * 2 + 16);
        out.reserve(need);
        let (res, read) = decoder.decode_to_string_without_replacement(src, &mut out, true);
        match res {
            encoding_rs::DecoderResult::InputEmpty => break,
            encoding_rs::DecoderResult::Malformed(_, _) => {
                if read == 0 {
                    break;
                }
                src = &src[read..];
                if src.is_empty() {
                    break;
                }
            }
            encoding_rs::DecoderResult::OutputFull => {
                if read == 0 {
                    out.reserve(1024);
                } else {
                    src = &src[read..];
                }
            }
        }
    }
    out
}

// ---------------- chunking ----------------

fn format_chunk_with_heading(heading: &str, body: &str) -> String {
    let trimmed = body.trim();
    if heading.is_empty() {
        return trimmed.to_string();
    }
    let prefix = format!("【{heading}】");
    if trimmed.starts_with(&prefix) {
        return trimmed.to_string();
    }
    format!("{prefix}\n{trimmed}")
}

fn split_long_piece(text: &str, max_len: i64, overlap: i64) -> Vec<String> {
    let cleaned: Vec<char> = text.trim().chars().collect();
    if cleaned.is_empty() {
        return Vec::new();
    }
    let max_len = max_len as usize;
    if cleaned.len() <= max_len {
        return vec![cleaned.iter().collect()];
    }
    let safe_overlap = std::cmp::max(0, std::cmp::min(overlap.max(0) as usize, max_len / 2));
    let mut pieces: Vec<String> = Vec::new();
    let n = cleaned.len();
    let mut start = 0usize;
    while start < n {
        let mut end = std::cmp::min(n, start + max_len);
        if end < n {
            let window_floor = start + std::cmp::max((max_len as f64 * 0.65) as usize, 60);
            let mut snap: Option<usize> = None;
            for idx in (window_floor..end).rev() {
                if matches!(cleaned[idx], '。' | '！' | '？' | '；' | '.' | '!' | '?' | '\n') {
                    snap = Some(idx + 1);
                    break;
                }
            }
            if let Some(s) = snap {
                if s > start {
                    end = s;
                }
            }
        }
        let piece: String = cleaned[start..end].iter().collect();
        let piece = piece.trim();
        if !piece.is_empty() {
            pieces.push(piece.to_string());
        }
        if end >= n {
            break;
        }
        let next_start = std::cmp::max(start + 1, end.saturating_sub(safe_overlap));
        start = next_start;
    }
    pieces
}

pub fn split_programmatic_chunks(
    text: &str,
    strategy: &str,
    max_len: i64,
    overlap: i64,
    delimiter: &str,
) -> Vec<Value> {
    let cleaned = text
        .replace('\0', "")
        .replace("\r\n", "\n")
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return Vec::new();
    }
    let raw_max = if max_len == 0 { 460 } else { max_len };
    let max_len = raw_max.clamp(120, 4000);
    let overlap = overlap.clamp(0, std::cmp::max(0, max_len / 2));

    if strategy == "none" {
        return vec![json!({
            "chunkIndex": 1,
            "sectionTitle": "",
            "content": cleaned,
            "charCount": char_len(&cleaned),
        })];
    }
    if strategy == "fixed_window" {
        let pieces = split_long_piece(&cleaned, max_len, overlap);
        return pieces
            .iter()
            .enumerate()
            .map(|(i, p)| {
                json!({
                    "chunkIndex": i + 1,
                    "sectionTitle": "",
                    "content": p,
                    "charCount": char_len(p),
                })
            })
            .collect();
    }
    if strategy == "delimiter" {
        let mut unescaped = if delimiter.is_empty() {
            "\n\n".to_string()
        } else {
            delimiter.to_string()
        };
        unescaped = unescaped
            .replace("\\r\\n", "\n")
            .replace("\\n", "\n")
            .replace("\\t", "\t");
        if unescaped.is_empty() {
            unescaped = "\n\n".to_string();
        }
        let parts: Vec<String> = cleaned
            .split(&unescaped)
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let mut chunks: Vec<Value> = Vec::new();
        let mut idx = 1;
        for part in &parts {
            for sub in split_long_piece(part, max_len, overlap) {
                chunks.push(json!({
                    "chunkIndex": idx,
                    "sectionTitle": "",
                    "content": sub,
                    "charCount": char_len(&sub),
                }));
                idx += 1;
            }
        }
        if chunks.is_empty() {
            let piece = first_chars(&cleaned, max_len as usize);
            return vec![json!({
                "chunkIndex": 1,
                "sectionTitle": "",
                "content": piece,
                "charCount": char_len(&piece),
            })];
        }
        return chunks;
    }

    // Default: heading_paragraph
    static HEAD_RE: OnceLock<Regex> = OnceLock::new();
    let head_re = HEAD_RE.get_or_init(|| Regex::new(r"^#{1,4}\s+.+").expect("regex"));
    static HEAD_STRIP_RE: OnceLock<Regex> = OnceLock::new();
    let head_strip_re =
        HEAD_STRIP_RE.get_or_init(|| Regex::new(r"^#{1,4}\s+").expect("regex"));
    static PARA_SPLIT_RE: OnceLock<Regex> = OnceLock::new();
    let para_re = PARA_SPLIT_RE.get_or_init(|| Regex::new(r"\n{2,}").expect("regex"));

    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current_heading = String::new();
    let mut current_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in cleaned.split('\n') {
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            in_fence = !in_fence;
            current_lines.push(line.to_string());
            continue;
        }
        if !in_fence && head_re.is_match(stripped).unwrap_or(false) {
            if !current_lines.is_empty() {
                sections.push((
                    current_heading.clone(),
                    current_lines.join("\n").trim().to_string(),
                ));
                current_lines.clear();
            }
            current_heading = head_strip_re.replace_all(stripped, "").to_string();
        } else {
            current_lines.push(line.to_string());
        }
    }
    if !current_lines.is_empty() {
        sections.push((
            current_heading.clone(),
            current_lines.join("\n").trim().to_string(),
        ));
    }

    let mut chunks: Vec<Value> = Vec::new();
    let mut idx = 1;
    for (heading, body) in sections {
        if body.is_empty() {
            if !heading.is_empty() {
                let content = format!("【{heading}】");
                chunks.push(json!({
                    "chunkIndex": idx,
                    "sectionTitle": heading,
                    "content": content,
                    "charCount": char_len(&content),
                }));
                idx += 1;
            }
            continue;
        }
        let paragraphs: Vec<String> = split_by_regex(&body, para_re)
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let mut buf = String::new();
        for para in paragraphs {
            let candidate = if !buf.is_empty() {
                format!("{buf}\n\n{para}").trim().to_string()
            } else {
                para.clone()
            };
            if char_len(&candidate) <= max_len as usize {
                buf = candidate;
                continue;
            }
            if !buf.is_empty() {
                let content = format_chunk_with_heading(&heading, &buf);
                chunks.push(json!({
                    "chunkIndex": idx,
                    "sectionTitle": heading,
                    "content": content,
                    "charCount": char_len(&content),
                }));
                idx += 1;
                buf.clear();
            }
            if char_len(&para) <= max_len as usize {
                buf = para;
            } else {
                for piece in split_long_piece(&para, max_len, overlap) {
                    let content = format_chunk_with_heading(&heading, &piece);
                    chunks.push(json!({
                        "chunkIndex": idx,
                        "sectionTitle": heading,
                        "content": content,
                        "charCount": char_len(&content),
                    }));
                    idx += 1;
                }
            }
        }
        if !buf.is_empty() {
            let content = format_chunk_with_heading(&heading, &buf);
            chunks.push(json!({
                "chunkIndex": idx,
                "sectionTitle": heading,
                "content": content,
                "charCount": char_len(&content),
            }));
            idx += 1;
        }
    }
    if chunks.is_empty() {
        let piece = first_chars(&cleaned, max_len as usize);
        return vec![json!({
            "chunkIndex": 1,
            "sectionTitle": "",
            "content": piece,
            "charCount": char_len(&piece),
        })];
    }
    chunks
}

fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb = b.iter().map(|y| y * y).sum::<f64>().sqrt();
    if na <= 1e-12 || nb <= 1e-12 {
        return 0.0;
    }
    (dot / (na * nb)).max(-1.0).min(1.0)
}

fn split_into_atomic_units(body: &str, max_unit_len: i64) -> Vec<String> {
    static FENCE_RE: OnceLock<Regex> = OnceLock::new();
    let fence_re = FENCE_RE.get_or_init(|| Regex::new(r"```[\s\S]*?```").expect("regex"));
    let mut blocks: Vec<String> = Vec::new();
    let mut pos = 0usize;
    for cap in fence_re.captures_iter(body).flatten() {
        let Some(m) = cap.get(0) else { continue };
        let before = body[pos..m.start()].trim();
        if !before.is_empty() {
            blocks.push(before.to_string());
        }
        let code_block = m.as_str().trim();
        if !code_block.is_empty() {
            blocks.push(code_block.to_string());
        }
        pos = m.end();
    }
    let tail = body[pos..].trim();
    if !tail.is_empty() {
        blocks.push(tail.to_string());
    }

    let mut raw_units: Vec<String> = Vec::new();
    static PARA_RE: OnceLock<Regex> = OnceLock::new();
    let para_re = PARA_RE.get_or_init(|| Regex::new(r"\n{2,}").expect("regex"));
    for blk in blocks {
        if blk.starts_with("```") {
            raw_units.extend(split_long_piece(&blk, max_unit_len, 40));
            continue;
        }
        let paras: Vec<String> = split_by_regex(&blk, para_re)
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        for para in paras {
            let sents = split_sentences(&para);
            for s in sents {
                if char_len(&s) > max_unit_len as usize {
                    raw_units.extend(split_long_piece(&s, max_unit_len, 40));
                } else {
                    raw_units.push(s);
                }
            }
        }
    }

    let mut merged: Vec<String> = Vec::new();
    let mut carry = String::new();
    for u in raw_units {
        let candidate = if !carry.is_empty() {
            format!("{carry}\n{u}").trim().to_string()
        } else {
            u
        };
        if char_len(&candidate) < 22 {
            carry = candidate;
        } else {
            merged.push(candidate);
            carry.clear();
        }
    }
    if !carry.is_empty() {
        if let Some(last) = merged.last_mut() {
            if char_len(last) + 1 + char_len(&carry) <= max_unit_len as usize {
                *last = format!("{last}\n{carry}");
            } else {
                merged.push(carry);
            }
        } else {
            merged.push(carry);
        }
    }
    merged
}

/// Mirrors `re.split(r"(?<=[。！？；!?;])\s*|\n+", para)` followed by strip/filter.
fn split_sentences(para: &str) -> Vec<String> {
    let chars: Vec<char> = para.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\n' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
            while i < chars.len() && chars[i] == '\n' {
                i += 1;
            }
            continue;
        }
        cur.push(ch);
        if matches!(ch, '。' | '！' | '？' | '；' | '!' | '?' | ';') {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
            while i + 1 < chars.len() && chars[i + 1].is_whitespace() {
                i += 1;
            }
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn blend_vec(v_main: &[f64], v_ctx: Option<&[f64]>, ctx_weight: f64) -> Vec<f64> {
    match v_ctx {
        Some(ctx) if ctx.len() == v_main.len() => {
            let w_main = 1.0 - ctx_weight;
            v_main
                .iter()
                .zip(ctx.iter())
                .map(|(a, b)| a * w_main + b * ctx_weight)
                .collect()
        }
        _ => v_main.to_vec(),
    }
}

pub async fn split_model_semantic_chunks(
    gateway: &ProviderGateway,
    tenant_id: &str,
    text: &str,
    site_id: Option<&str>,
    max_len: i64,
    min_len: i64,
    semantic_threshold: f64,
) -> Value {
    let started = Instant::now();
    let cleaned = text
        .replace('\0', "")
        .replace("\r\n", "\n")
        .trim()
        .to_string();
    let runtime = gateway
        .resolver
        .get_active_embedding_runtime(tenant_id, site_id)
        .await;
    if runtime.get("configured").and_then(|v| v.as_bool()) != Some(true) {
        return json!({
            "ok": false,
            "configured": false,
            "code": "EMBEDDING_NOT_CONFIGURED",
            "error": "尚未配置向量化模型，请先完成向量化模型配置后再执行模型切片",
            "chunks": [],
        });
    }
    if cleaned.is_empty() {
        let pn = runtime
            .get("providerName")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let model = runtime.get("model").and_then(|v| v.as_str()).unwrap_or("");
        return json!({
            "ok": true,
            "configured": true,
            "embeddingModel": format!("{pn}:{model}"),
            "chunks": [],
            "latencyMs": 0,
        });
    }
    let raw_max = if max_len == 0 { 520 } else { max_len };
    let max_len = raw_max.clamp(160, 4000);
    let raw_min = if min_len == 0 { 80 } else { min_len };
    let min_len = raw_min.clamp(40, std::cmp::max(40, max_len / 2));
    let mut sem_threshold = if semantic_threshold == 0.0 {
        0.72
    } else {
        semantic_threshold
    };
    sem_threshold = sem_threshold.max(0.35).min(0.95);

    static HEAD_RE: OnceLock<Regex> = OnceLock::new();
    let head_re = HEAD_RE.get_or_init(|| Regex::new(r"^#{1,3}\s+.+").expect("regex"));
    static HEAD_STRIP_RE: OnceLock<Regex> = OnceLock::new();
    let head_strip_re =
        HEAD_STRIP_RE.get_or_init(|| Regex::new(r"^#{1,3}\s+").expect("regex"));

    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut current_heading = String::new();
    let mut current_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in cleaned.split('\n') {
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            in_fence = !in_fence;
            current_lines.push(line.to_string());
            continue;
        }
        if !in_fence && head_re.is_match(stripped).unwrap_or(false) {
            if !current_lines.is_empty() {
                let units = split_into_atomic_units(current_lines.join("\n").trim(), max_len);
                if !units.is_empty() {
                    sections.push((current_heading.clone(), units));
                }
                current_lines.clear();
            }
            current_heading = head_strip_re.replace_all(stripped, "").to_string();
        } else {
            current_lines.push(line.to_string());
        }
    }
    if !current_lines.is_empty() {
        let units = split_into_atomic_units(current_lines.join("\n").trim(), max_len);
        if !units.is_empty() {
            sections.push((current_heading.clone(), units));
        }
    }
    if sections.is_empty() {
        sections.push((String::new(), vec![first_chars(&cleaned, max_len as usize)]));
    }

    let total_raw_units: usize = sections.iter().map(|(_, u)| u.len()).sum();
    if total_raw_units > 200 {
        let target_unit_floor = std::cmp::min(
            (max_len / 2) as usize,
            std::cmp::max(120, char_len(&cleaned) / 180),
        );
        let mut coalesced: Vec<(String, Vec<String>)> = Vec::new();
        for (heading, units) in &sections {
            let mut packed: Vec<String> = Vec::new();
            let mut buf = String::new();
            for u in units {
                let cand = if !buf.is_empty() {
                    format!("{buf}\n{u}").trim().to_string()
                } else {
                    u.clone()
                };
                if !buf.is_empty() && char_len(&cand) > max_len as usize {
                    packed.push(buf.clone());
                    buf = u.clone();
                } else if char_len(&cand) < target_unit_floor {
                    buf = cand;
                } else {
                    packed.push(cand);
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                if let Some(last) = packed.last_mut() {
                    if char_len(last) + 1 + char_len(&buf) <= max_len as usize {
                        *last = format!("{last}\n{buf}");
                    } else {
                        packed.push(buf.clone());
                    }
                } else {
                    packed.push(buf.clone());
                }
            }
            if !packed.is_empty() {
                coalesced.push((heading.clone(), packed));
            }
        }
        if !coalesced.is_empty() {
            sections = coalesced;
        }
    }

    let mut flat_units: Vec<String> = Vec::new();
    let mut section_ranges: Vec<(String, Vec<String>, usize, usize)> = Vec::new();
    for (heading, units) in &sections {
        let s_idx = flat_units.len();
        for u in units {
            flat_units.push(first_chars(u, 480));
        }
        let e_idx = flat_units.len();
        section_ranges.push((heading.clone(), units.clone(), s_idx, e_idx));
    }

    let mut all_vectors: Vec<Vec<f64>> = Vec::new();
    let mut embed_model_name: Option<String> = None;
    let mut orig_dim: i64 = 0;
    let mut idx = 0usize;
    while idx < flat_units.len() {
        let end = std::cmp::min(idx + 32, flat_units.len());
        let sub_units: Vec<String> = flat_units[idx..end].to_vec();
        let res = gateway.embed_texts(tenant_id, &sub_units, site_id).await;
        let ok_res = res.as_ref().and_then(|r| {
            r.get("vectors")
                .and_then(|v| v.as_array())
                .filter(|a| a.len() == sub_units.len())
                .map(|_| r)
        });
        let Some(r) = ok_res else {
            return json!({
                "ok": false,
                "configured": true,
                "code": "EMBEDDING_CALL_FAILED",
                "error": "调用向量化模型失败，请检查向量化模型的 API Key、Base URL 与模型名称是否有效",
                "chunks": [],
            });
        };
        if let Some(vecs) = r.get("vectors").and_then(|v| v.as_array()) {
            for v in vecs {
                let vec: Vec<f64> = v
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                all_vectors.push(vec);
            }
        }
        embed_model_name = r.get("model").and_then(|v| v.as_str()).map(|s| s.to_string());
        orig_dim = r
            .get("origDim")
            .and_then(|v| py_to_f64_opt(Some(v)))
            .map(|f| f as i64)
            .unwrap_or(0);
        idx = end;
    }

    let mut all_adj_sims: Vec<f64> = Vec::new();
    let mut section_sims_list: Vec<(String, Vec<String>, Vec<f64>)> = Vec::new();
    for (heading, units, s_idx, e_idx) in &section_ranges {
        let vecs = &all_vectors[*s_idx..*e_idx];
        let mut sims: Vec<f64> = Vec::new();
        if vecs.len() >= 2 {
            for i in 0..vecs.len() - 1 {
                let left_ctx = if i > 0 { Some(vecs[i - 1].as_slice()) } else { None };
                let left_vec = blend_vec(&vecs[i], left_ctx, 0.25);
                let right_ctx = if i + 2 < vecs.len() {
                    Some(vecs[i + 2].as_slice())
                } else {
                    None
                };
                let right_vec = blend_vec(&vecs[i + 1], right_ctx, 0.25);
                sims.push(cosine_similarity(&left_vec, &right_vec));
            }
        }
        all_adj_sims.extend(sims.iter().cloned());
        section_sims_list.push((heading.clone(), units.clone(), sims));
    }

    let mut effective_threshold = sem_threshold;
    if all_adj_sims.len() >= 4 {
        let mut sorted_sims = all_adj_sims.clone();
        sorted_sims.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let q_ratio = ((sem_threshold - 0.40) / 0.55 * 0.56 + 0.12).max(0.12).min(0.68);
        let q_idx = std::cmp::min(
            sorted_sims.len() - 1,
            std::cmp::max(0, (sorted_sims.len() as f64 * q_ratio) as i64) as usize,
        );
        let quantile_sim = sorted_sims[q_idx];
        effective_threshold =
            py_round_ndigits(sem_threshold * 0.52 + quantile_sim * 0.48, 4);
    }

    let mut chunks: Vec<Value> = Vec::new();
    let mut chunk_idx = 1i64;
    for (heading, units, sims) in &section_sims_list {
        let mut buf_units: Vec<String> = Vec::new();
        let mut buf_sims: Vec<f64> = Vec::new();
        let mut flush_buf = |chunks: &mut Vec<Value>,
                             chunk_idx: &mut i64,
                             buf_units: &mut Vec<String>,
                             buf_sims: &mut Vec<f64>| {
            if buf_units.is_empty() {
                return;
            }
            let joined = buf_units.join("\n").trim().to_string();
            if !joined.is_empty() {
                let content = format_chunk_with_heading(heading, &joined);
                let cohesion = if !buf_sims.is_empty() {
                    py_round_ndigits(buf_sims.iter().sum::<f64>() / buf_sims.len() as f64, 2)
                } else {
                    0.92
                };
                let semantic_score = cohesion.max(0.35).min(0.99);
                chunks.push(json!({
                    "chunkIndex": *chunk_idx,
                    "sectionTitle": heading,
                    "content": content,
                    "charCount": char_len(&content),
                    "semanticScore": semantic_score,
                }));
                *chunk_idx += 1;
            }
            buf_units.clear();
            buf_sims.clear();
        };
        for (i, unit) in units.iter().enumerate() {
            let current_text = buf_units.join("\n");
            let candidate_len = if !current_text.is_empty() {
                char_len(&current_text) + 1 + char_len(unit)
            } else {
                char_len(unit)
            };
            if !buf_units.is_empty() && candidate_len > max_len as usize {
                flush_buf(&mut chunks, &mut chunk_idx, &mut buf_units, &mut buf_sims);
            }
            buf_units.push(unit.clone());
            let current_len = char_len(&buf_units.join("\n"));
            if i < sims.len() {
                let next_sim = sims[i];
                if current_len >= min_len as usize && next_sim < effective_threshold {
                    flush_buf(&mut chunks, &mut chunk_idx, &mut buf_units, &mut buf_sims);
                } else {
                    buf_sims.push(next_sim);
                }
            }
        }
        flush_buf(&mut chunks, &mut chunk_idx, &mut buf_units, &mut buf_sims);
    }

    let latency_ms = started.elapsed().as_millis() as i64;
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("configured".into(), json!(true));
    out.insert("embeddingModel".into(), json!(embed_model_name));
    out.insert("origDim".into(), json!(orig_dim));
    out.insert("effectiveThreshold".into(), json!(effective_threshold));
    out.insert("latencyMs".into(), json!(latency_ms));
    out.insert("chunks".into(), json!(chunks));
    Value::Object(out)
}

// ---------------- HTTP handlers ----------------

use crate::ai_runtime::verify_internal_token;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::sync::Arc;

fn unprocessable(msg: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": msg})),
    )
        .into_response()
}

pub async fn parse_document_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let filename = match obj.get("filename") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: filename"),
    };
    let content_b64 = match obj.get("contentBase64") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: contentBase64"),
    };
    let strategy = obj
        .get("strategy")
        .and_then(|v| v.as_str())
        .unwrap_or("heading_paragraph")
        .to_string();
    let max_len = obj.get("maxLen").and_then(|v| v.as_i64()).unwrap_or(460);
    let overlap = obj.get("overlap").and_then(|v| v.as_i64()).unwrap_or(60);
    let delimiter = obj
        .get("delimiter")
        .and_then(|v| v.as_str())
        .unwrap_or("\n\n")
        .to_string();
    let text = match parse_document_bytes(&filename, &content_b64) {
        Ok(t) => t,
        Err(err) => {
            let msg = format!("文档解析失败：{}", first_chars(&err, 200));
            return (StatusCode::BAD_REQUEST, Json(json!({"detail": msg}))).into_response();
        }
    };
    let chunks = split_programmatic_chunks(&text, &strategy, max_len, overlap, &delimiter);
    Json(json!({"text": text, "chunks": chunks})).into_response()
}

pub async fn chunk_document_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let tenant_id = match obj.get("tenantId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: tenantId"),
    };
    let site_id = obj.get("siteId").and_then(|v| v.as_str()).map(|s| s.to_string());
    let text = match obj.get("text") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: text"),
    };
    let mode_raw = obj.get("mode").and_then(|v| v.as_str()).unwrap_or("program");
    let mode = if matches!(mode_raw, "none" | "program" | "model") {
        mode_raw
    } else {
        "program"
    };
    let strategy = obj
        .get("strategy")
        .and_then(|v| v.as_str())
        .unwrap_or("heading_paragraph")
        .to_string();
    let max_len = obj.get("maxLen").and_then(|v| v.as_i64()).unwrap_or(460);
    let min_len = obj.get("minLen").and_then(|v| v.as_i64()).unwrap_or(80);
    let overlap = obj.get("overlap").and_then(|v| v.as_i64()).unwrap_or(60);
    let delimiter = obj
        .get("delimiter")
        .and_then(|v| v.as_str())
        .unwrap_or("\n\n")
        .to_string();
    let semantic_threshold = obj
        .get("semanticThreshold")
        .and_then(|v| py_to_f64_opt(Some(v)))
        .unwrap_or(0.72);
    if mode == "none" {
        let chunks = split_programmatic_chunks(&text, "none", 460, 60, "\n\n");
        return Json(json!({"ok": true, "configured": true, "mode": "none", "chunks": chunks}))
            .into_response();
    }
    if mode == "model" {
        let res = split_model_semantic_chunks(
            &state.ai,
            &tenant_id,
            &text,
            site_id.as_deref(),
            max_len,
            min_len,
            semantic_threshold,
        )
        .await;
        let mut out = Map::new();
        out.insert("mode".into(), json!("model"));
        if let Value::Object(m) = res {
            for (k, v) in m {
                out.insert(k, v);
            }
        }
        return Json(Value::Object(out)).into_response();
    }
    let chunks = split_programmatic_chunks(&text, &strategy, max_len, overlap, &delimiter);
    Json(json!({"ok": true, "configured": true, "mode": "program", "chunks": chunks}))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_utf8_and_gb18030() {
        let b64 = STANDARD.encode("你好\0世界".as_bytes());
        assert_eq!(parse_document_bytes("a.md", &b64).unwrap(), "你好世界");
        let (enc, _, _) = encoding_rs::GB18030.encode("中文测试");
        let b64 = STANDARD.encode(&enc);
        assert_eq!(parse_document_bytes("a.txt", &b64).unwrap(), "中文测试");
    }

    #[test]
    fn chunk_heading_paragraph() {
        let text = "# 标题一\n\n第一段内容。\n\n第二段内容。\n\n## 标题二\n\n子段落。";
        let chunks = split_programmatic_chunks(text, "heading_paragraph", 460, 60, "\n\n");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0]["sectionTitle"], "标题一");
        assert_eq!(chunks[0]["content"], "【标题一】\n第一段内容。\n\n第二段内容。");
        assert_eq!(chunks[1]["content"], "【标题二】\n子段落。");
    }

    #[test]
    fn chunk_strategies() {
        let text = "aaaa\n\nbbbb\n\ncccc";
        let none = split_programmatic_chunks(text, "none", 460, 60, "\n\n");
        assert_eq!(none.len(), 1);
        let delim = split_programmatic_chunks(text, "delimiter", 120, 20, "\\n\\n");
        assert_eq!(delim.len(), 3);
        assert_eq!(delim[1]["charCount"], 4);
        let fixed = split_programmatic_chunks(&"长".repeat(300), "fixed_window", 120, 20, "\n\n");
        assert!(fixed.len() >= 2);
    }
}

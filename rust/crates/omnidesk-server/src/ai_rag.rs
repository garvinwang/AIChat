//! Port of hybrid_search_chunks / find_duplicate_chunk / tokenize helpers from
//! apps/ai-engine/app/rag_and_docs.py (task 3.2).

use crate::ai_gateway::ProviderGateway;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};

const CN_STOP_BIGRAMS: &[&str] = &[
    "请问", "什么", "哪些", "怎么", "如何", "可以", "能否", "是否", "一下", "我们", "你们", "他们",
    "这个", "那个", "这些", "那些", "需要", "想要", "了解", "咨询", "或者", "以及", "关于", "的话",
    "就是", "还是",
];

pub fn tokenize(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    // Regex: [A-Za-z0-9_\-\.]+|[\u4e00-\u9fff]{2,}
    let mut runs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut kind = 0u8; // 1 = ascii run, 2 = cjk run
    for ch in lower.chars() {
        let k = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            1
        } else if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            2
        } else {
            0
        };
        if k != 0 && k == kind {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                runs.push(std::mem::take(&mut cur));
            }
            kind = k;
            if k != 0 {
                cur.push(ch);
            }
        }
    }
    if !cur.is_empty() {
        runs.push(cur);
    }

    let stop = |s: &str| CN_STOP_BIGRAMS.contains(&s);
    let mut seen: Vec<String> = Vec::new();
    for run in runs {
        let is_ascii_run = run.chars().next().map(|c| c.is_ascii()).unwrap_or(false);
        if is_ascii_run {
            if run.chars().count() >= 2 && !seen.contains(&run) {
                seen.push(run);
            }
        } else {
            let chars: Vec<char> = run.chars().collect();
            if chars.len() < 2 {
                continue;
            }
            if chars.len() <= 4 && !stop(&run) && !seen.contains(&run) {
                seen.push(run.clone());
            }
            for i in 0..chars.len() - 1 {
                let bg: String = chars[i..i + 2].iter().collect();
                if !stop(&bg) && !seen.contains(&bg) {
                    seen.push(bg);
                }
            }
        }
    }
    seen.truncate(24);
    seen
}

/// Python f"{x:.6f}" vector literal for pgvector.
pub fn vector_literal(vec: &[f64]) -> String {
    let mut s = String::from("[");
    for (i, x) in vec.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{:.6}", x));
    }
    s.push(']');
    s
}

/// Python-compatible round(x, 2) (correctly rounded to 2 decimal places, ties to even).
pub fn py_round2(x: f64) -> f64 {
    format!("{:.2}", x).parse::<f64>().unwrap_or(x)
}

#[derive(Clone)]
struct Candidate {
    chunk_id: String,
    source_id: String,
    source_title: String,
    source_type: String,
    site_ids: Vec<String>,
    audience: String,
    content: String,
    bm25_raw: f64,
    trgm_raw: f64,
    bm25_score: f64,
    trgm_score: f64,
    kw_hits: i64,
}

fn slice_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn row_string(r: &sqlx::postgres::PgRow, col: &str) -> String {
    r.try_get::<Option<String>, _>(col)
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn row_opt_string(r: &sqlx::postgres::PgRow, col: &str) -> Option<String> {
    r.try_get::<Option<String>, _>(col).ok().flatten()
}

pub async fn hybrid_search_chunks(
    gateway: &ProviderGateway,
    pool: &PgPool,
    tenant_id: &str,
    query: &str,
    site_id: Option<&str>,
    audience: Option<&str>,
    top_k: i64,
    include_published_faqs: bool,
) -> (Vec<Value>, String) {
    let tokens = tokenize(query);
    let q_lower = query.to_lowercase();
    let site_filter = site_id.filter(|s| !s.is_empty());

    // Try vector embedding if embedding route is configured
    let embed_res = gateway
        .embed_texts(tenant_id, &[query.to_string()], site_filter)
        .await;
    let mut query_vec: Option<Vec<f64>> = None;
    let mut embed_model: Option<String> = None;
    if let Some(res) = &embed_res {
        if let Some(vecs) = res.get("vectors").and_then(|v| v.as_array()) {
            if !vecs.is_empty() {
                let v0: Vec<f64> = vecs[0]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                query_vec = Some(v0);
                embed_model = res
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            }
        }
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut cand_index: HashMap<String, usize> = HashMap::new();
    let mut vec_rank_map: HashMap<String, usize> = HashMap::new();
    let mut vec_sim_map: HashMap<String, f64> = HashMap::new();
    let mut used_vector = false;

    // where clause shared by vector & lexical queries (params: $2 tenant, optional site)
    let mut where_parts = vec!["kc.tenant_id = $2::uuid".to_string()];
    let mut next_param = 3usize;
    if let Some(sid) = site_filter {
        where_parts.push(format!(
            "(${next_param}::uuid = ANY(kc.site_ids) OR cardinality(kc.site_ids) = 0)"
        ));
        next_param += 1;
    }
    if audience == Some("public") {
        where_parts.push("kc.audience = 'public'".to_string());
    }
    let where_sql = where_parts.join(" AND ");

    // 1. Vector HNSW Top-20 (strictly scoped to matching embedding_model)
    if let (Some(qv), Some(em)) = (
        query_vec.as_ref().filter(|v| !v.is_empty()),
        embed_model.as_deref().filter(|s| !s.is_empty()),
    ) {
        let vec_lit = vector_literal(qv);
        let sql = format!(
            "SELECT kc.id::text AS id, kc.source_id::text AS source_id, ks.title,
                    kc.site_ids::text[] AS site_ids, kc.audience, kc.content,
                    GREATEST(0.0, 1.0 - (kc.embedding <=> $1::vector))::float8 AS vec_sim
             FROM knowledge_chunks kc
             JOIN knowledge_sources ks ON ks.id = kc.source_id
             WHERE {where_sql}
               AND kc.embedding IS NOT NULL
               AND kc.embedding_model = ${next_param}
             ORDER BY kc.embedding <=> $1::vector ASC
             LIMIT 20"
        );
        let mut q = sqlx::query(&sql).bind(&vec_lit).bind(tenant_id);
        if let Some(sid) = site_filter {
            q = q.bind(sid);
        }
        q = q.bind(em);
        if let Ok(rows) = q.fetch_all(pool).await {
            if !rows.is_empty() {
                used_vector = true;
                for (i, r) in rows.iter().enumerate() {
                    let cid: String = row_string(r, "id");
                    let rank = i + 1;
                    vec_rank_map.insert(cid.clone(), rank);
                    let vec_sim: f64 = r.try_get("vec_sim").unwrap_or(0.0);
                    vec_sim_map.insert(cid.clone(), vec_sim);
                    let cand = Candidate {
                        chunk_id: cid.clone(),
                        source_id: row_string(r, "source_id"),
                        source_title: row_string(r, "title"),
                        source_type: "knowledge".to_string(),
                        site_ids: r
                            .try_get::<Vec<String>, _>("site_ids")
                            .unwrap_or_default(),
                        audience: row_string(r, "audience"),
                        content: row_string(r, "content"),
                        bm25_raw: 0.0,
                        trgm_raw: 0.0,
                        bm25_score: 0.0,
                        trgm_score: 0.0,
                        kw_hits: 0,
                    };
                    if let Some(&existing) = cand_index.get(&cid) {
                        candidates[existing] = cand;
                    } else {
                        cand_index.insert(cid, candidates.len());
                        candidates.push(cand);
                    }
                }
            }
        }
    }

    // 2. BM25 + pg_trgm + Chinese-bigram candidate boost Top-60
    let token_patterns: Vec<String> = tokens
        .iter()
        .take(10)
        .map(|t| format!("%{t}%"))
        .collect();
    let tok_param = next_param;
    let lex_sql = format!(
        "SELECT kc.id::text AS id, kc.source_id::text AS source_id, ks.title,
                kc.site_ids::text[] AS site_ids, kc.audience, kc.content,
                COALESCE(ts_rank(kc.tsv, plainto_tsquery('simple', $1)), 0)::float8 AS bm25,
                COALESCE(similarity(kc.content, $1), 0)::float8 AS trgm
         FROM knowledge_chunks kc
         JOIN knowledge_sources ks ON ks.id = kc.source_id
         WHERE {where_sql}
         ORDER BY
           (COALESCE(ts_rank(kc.tsv, plainto_tsquery('simple', $1)), 0) * 2.0 +
            COALESCE(similarity(kc.content, $1), 0) +
            CASE WHEN cardinality(${tok_param}::text[]) > 0
                      AND (ks.title || ' ' || kc.content) ILIKE ANY(${tok_param}::text[])
                 THEN 0.35 ELSE 0.0 END) DESC,
           kc.created_at DESC
         LIMIT 60"
    );
    let mut lq = sqlx::query(&lex_sql).bind(query).bind(tenant_id);
    if let Some(sid) = site_filter {
        lq = lq.bind(sid);
    }
    lq = lq.bind(&token_patterns);
    if let Ok(rows) = lq.fetch_all(pool).await {
        for r in &rows {
            let cid: String = row_string(r, "id");
            let bm25_raw: f64 = r.try_get("bm25").unwrap_or(0.0);
            let trgm_raw: f64 = r.try_get("trgm").unwrap_or(0.0);
            if let Some(&idx) = cand_index.get(&cid) {
                candidates[idx].bm25_raw = bm25_raw;
                candidates[idx].trgm_raw = trgm_raw;
            } else {
                let cand = Candidate {
                    chunk_id: cid.clone(),
                    source_id: row_string(r, "source_id"),
                    source_title: row_string(r, "title"),
                    source_type: "knowledge".to_string(),
                    site_ids: r
                        .try_get::<Vec<String>, _>("site_ids")
                        .unwrap_or_default(),
                    audience: row_string(r, "audience"),
                    content: row_string(r, "content"),
                    bm25_raw,
                    trgm_raw,
                    bm25_score: 0.0,
                    trgm_score: 0.0,
                    kw_hits: 0,
                };
                cand_index.insert(cid, candidates.len());
                candidates.push(cand);
            }
        }
    }

    // 3. Published FAQ documents direct retrieval
    if include_published_faqs {
        let existing_kb_source_ids: HashSet<String> = candidates
            .iter()
            .filter(|c| !c.source_id.is_empty())
            .map(|c| c.source_id.clone())
            .collect();
        let mut faq_where = vec![
            "fd.tenant_id = $2::uuid".to_string(),
            "fd.status = 'published'".to_string(),
        ];
        let mut faq_next = 3usize;
        if let Some(sid) = site_filter {
            faq_where.push(format!(
                "(fd.site_id = ${faq_next}::uuid OR fd.site_id IS NULL)"
            ));
            faq_next += 1;
        }
        if audience == Some("public") {
            faq_where.push("fd.audience = 'public'".to_string());
        }
        let faq_where_sql = faq_where.join(" AND ");
        let faq_tok = faq_next;
        let faq_sql = format!(
            "SELECT fd.id::text AS id, fd.question, fd.answer_md, fd.category,
                    fd.site_id::text AS site_id, fd.audience,
                    fd.knowledge_source_id::text AS knowledge_source_id,
                    COALESCE(similarity(fd.question || ' ' || fd.answer_md, $1), 0)::float8 AS trgm
             FROM faq_documents fd
             WHERE {faq_where_sql}
             ORDER BY
               (COALESCE(similarity(fd.question || ' ' || fd.answer_md, $1), 0) +
                CASE WHEN cardinality(${faq_tok}::text[]) > 0
                          AND (fd.question || ' ' || fd.answer_md) ILIKE ANY(${faq_tok}::text[])
                     THEN 0.45 ELSE 0.0 END) DESC,
               fd.question_hit_count DESC
             LIMIT 20"
        );
        let mut fq = sqlx::query(&faq_sql).bind(query).bind(tenant_id);
        if let Some(sid) = site_filter {
            fq = fq.bind(sid);
        }
        fq = fq.bind(&token_patterns);
        if let Ok(rows) = fq.fetch_all(pool).await {
            for fr in &rows {
                let ks_id = row_opt_string(fr, "knowledge_source_id");
                if let Some(ks) = ks_id.as_deref().filter(|s| !s.is_empty()) {
                    if existing_kb_source_ids.contains(ks) {
                        continue;
                    }
                }
                let faq_raw_id = row_string(fr, "id");
                let fid = format!("faq:{faq_raw_id}");
                let question_txt = row_string(fr, "question").trim().to_string();
                let answer_txt = row_string(fr, "answer_md").trim().to_string();
                let content_txt = format!(
                    "问：{}\n答：{}",
                    question_txt,
                    slice_chars(&answer_txt, 900)
                );
                let faq_site = row_opt_string(fr, "site_id").filter(|s| !s.is_empty());
                let faq_aud = row_opt_string(fr, "audience")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "public".to_string());
                let trgm: f64 = fr.try_get("trgm").unwrap_or(0.0);
                let cand = Candidate {
                    chunk_id: fid.clone(),
                    source_id: faq_raw_id,
                    source_title: format!("FAQ·{}", slice_chars(&question_txt, 42)),
                    source_type: "faq".to_string(),
                    site_ids: faq_site.into_iter().collect(),
                    audience: faq_aud,
                    content: content_txt,
                    bm25_raw: 0.0,
                    trgm_raw: trgm,
                    bm25_score: 0.0,
                    trgm_score: 0.0,
                    kw_hits: 0,
                };
                if let Some(&existing) = cand_index.get(&fid) {
                    candidates[existing] = cand;
                } else {
                    cand_index.insert(fid, candidates.len());
                    candidates.push(cand);
                }
            }
        }
    }

    // Compute lexical scores & RRF fusion
    let tok_count = tokens.len() as f64;
    let mut lex_list: Vec<(usize, f64)> = Vec::new();
    for (i, c) in candidates.iter_mut().enumerate() {
        let title_lower = c.source_title.to_lowercase();
        let content_lower = c.content.to_lowercase();
        let haystack = format!("{title_lower} {content_lower}");
        let kw_hits = tokens.iter().filter(|t| haystack.contains(t.as_str())).count() as i64;
        let content_hits = tokens
            .iter()
            .filter(|t| content_lower.contains(t.as_str()))
            .count() as f64;
        let title_hits = tokens
            .iter()
            .filter(|t| title_lower.contains(t.as_str()))
            .count() as f64;
        let effective_denom = 1.0_f64.max(tok_count.min(2.5_f64.max(tok_count * 0.45)));
        let capped_title_hits = (title_hits * 0.35).min(effective_denom * 0.35);
        let weighted_hits = content_hits * 1.15 + capped_title_hits;
        let kw_ratio = (weighted_hits / effective_denom).min(1.0);
        let exact_bonus = if haystack.contains(&q_lower) { 0.25 } else { 0.0 };
        let bm25_score = (c.bm25_raw * 4.0 + kw_ratio * 0.78 + exact_bonus)
            .max(0.15)
            .min(0.98);
        let trgm_bonus = if content_hits > 0.0 {
            0.18
        } else if kw_hits > 0 {
            0.10
        } else {
            0.04
        };
        let trgm_score = (c.trgm_raw * 1.8 + kw_ratio * 0.68 + trgm_bonus)
            .max(0.15)
            .min(0.98);
        c.bm25_score = py_round2(bm25_score);
        c.kw_hits = kw_hits;
        c.trgm_score = py_round2(trgm_score);
        lex_list.push((i, bm25_score * 0.58 + trgm_score * 0.42));
    }
    lex_list.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut lex_rank_map: HashMap<usize, usize> = HashMap::new();
    for (idx, (ci, _)) in lex_list.iter().enumerate() {
        lex_rank_map.insert(*ci, idx + 1);
    }

    // scored: (candidate index, fused score, bm25Score, vectorScore)
    let mut scored: Vec<(usize, f64, f64, f64)> = Vec::new();
    for (ci, c) in candidates.iter().enumerate() {
        let bm25_s = c.bm25_score;
        let (vec_s, fused) = if used_vector && vec_sim_map.contains_key(&c.chunk_id) {
            let sim = vec_sim_map[&c.chunk_id];
            let vec_s = py_round2(sim.max(0.15).min(0.99));
            let vr = *vec_rank_map.get(&c.chunk_id).unwrap_or(&60) as f64;
            let lr = *lex_rank_map.get(&ci).unwrap_or(&60) as f64;
            let rrf = (1.0 / (60.0 + vr)) + (1.0 / (60.0 + lr));
            let fused = py_round2(vec_s * 0.58 + bm25_s * 0.30 + (rrf * 4.0).min(0.12)).min(0.99);
            (vec_s, fused)
        } else {
            let vec_s = c.trgm_score;
            let mut fused = py_round2(bm25_s * 0.48 + vec_s * 0.52).min(0.98);
            if c.kw_hits == 0 && c.trgm_raw < 0.04 && c.bm25_raw == 0.0 {
                fused = fused.min(0.41);
            }
            (vec_s, fused)
        };
        let score = py_round2(fused.max(0.22));
        scored.push((ci, score, bm25_s, vec_s));
    }
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let max_candidates = std::cmp::max(top_k, 12).max(0) as usize;
    let top_scored: Vec<(usize, f64, f64, f64)> =
        scored.into_iter().take(max_candidates).collect();
    let docs: Vec<String> = top_scored
        .iter()
        .map(|(ci, _, _, _)| candidates[*ci].content.clone())
        .collect();

    let engine_label = if used_vector {
        "pgvector+bm25"
    } else {
        "bm25+trgm-fallback"
    };
    let reranked = gateway
        .rerank(tenant_id, query, &docs, top_k, site_filter)
        .await;
    if let Some(list) = reranked {
        if !list.is_empty() {
            let mut reordered: Vec<Value> = Vec::new();
            for (idx, rel) in list {
                if idx >= 0 && (idx as usize) < top_scored.len() {
                    let (ci, score, bm25_s, vec_s) = top_scored[idx as usize];
                    let c = &candidates[ci];
                    let new_score = py_round2(rel.max(0.25).min(0.99));
                    let _ = score;
                    let mut item = build_item(c, new_score, bm25_s, vec_s);
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("score".into(), json!(new_score));
                    }
                    reordered.push(item);
                }
            }
            if !reordered.is_empty() {
                let take = top_k.max(0) as usize;
                reordered.truncate(take);
                return (reordered, format!("{engine_label}+rerank"));
            }
        }
    }

    let take = top_k.max(0) as usize;
    let items: Vec<Value> = top_scored
        .iter()
        .take(take)
        .map(|(ci, score, bm25_s, vec_s)| build_item(&candidates[*ci], *score, *bm25_s, *vec_s))
        .collect();
    (items, engine_label.to_string())
}

fn build_item(c: &Candidate, score: f64, bm25_score: f64, vector_score: f64) -> Value {
    json!({
        "chunkId": c.chunk_id,
        "sourceId": c.source_id,
        "sourceTitle": c.source_title,
        "sourceType": c.source_type,
        "siteIds": c.site_ids,
        "audience": c.audience,
        "content": c.content,
        "score": score,
        "bm25Score": bm25_score,
        "vectorScore": vector_score,
    })
}

/// Mirrors find_duplicate_chunk() in rag_and_docs.py.
pub async fn find_duplicate_chunk(
    gateway: &ProviderGateway,
    pool: &PgPool,
    tenant_id: &str,
    question_text: &str,
) -> (Option<String>, f64) {
    let (hits, _) = hybrid_search_chunks(
        gateway,
        pool,
        tenant_id,
        question_text,
        None,
        None,
        1,
        false,
    )
    .await;
    match hits.first() {
        Some(first) => (
            first
                .get("chunkId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            first.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0),
        ),
        None => (None, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_mixed_cjk_ascii() {
        assert_eq!(
            tokenize("请问产品有哪些版本和报价？SDK v2.0"),
            vec![
                "问产", "产品", "品有", "有哪", "些版", "版本", "本和", "和报", "报价", "sdk", "v2.0"
            ]
        );
        // whole<=4 CJK run kept + bigrams, dedup preserves first-seen order
        assert_eq!(tokenize("如何退款 如何退款"), vec!["如何退款", "何退", "退款"]);
        // single CJK char ignored; single ASCII char ignored
        assert!(tokenize("的 a ！").is_empty());
        // cap at 24 tokens
        let long = (0..40)
            .map(|i| format!("词{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let long_tokens = tokenize(&long);
        assert_eq!(long_tokens.len(), 24);
    }

    #[test]
    fn vector_literal_has_six_decimals() {
        assert_eq!(
            vector_literal(&[0.6, 0.8, 0.0, -0.0000001]),
            "[0.600000,0.800000,0.000000,-0.000000]"
        );
    }

    #[test]
    fn py_round2_matches_python() {
        assert_eq!(py_round2(0.125), 0.12);
        assert_eq!(py_round2(0.135), 0.14);
        assert_eq!(py_round2(2.675), 2.67);
        assert_eq!(py_round2(0.584999999), 0.58);
    }
}

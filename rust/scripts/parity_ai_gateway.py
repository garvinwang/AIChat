# Node-free Python parity probe for apps/ai-engine/app/gateway.py (task 3.1).
# Executed inside the omnidesk-ai-engine container via `python -c <this file>` with
# DATABASE_URL/APP_MASTER_KEY (and optionally LLM_* for env fallback) overridden.
# Reads JSON (a single action object or an array batch) from stdin and prints JSON.
import asyncio
import json
import os
import sys

sys.path.insert(0, "/app/apps/ai-engine")

import psycopg  # noqa: E402
from app.crypto_utils import scrub_pii  # noqa: E402
from app.gateway import DATABASE_URL, ProviderGateway, RuntimeResolver, normalize_embedding_1536  # noqa: E402
from app.rag_and_docs import _tokenize, find_duplicate_chunk, hybrid_search_chunks  # noqa: E402
from app import main as ai_main  # noqa: E402


async def dispatch(resolver, gateway, a):
    action = a.get("action", "")
    tenant = a.get("tenantId") or "11111111-1111-4111-8111-111111111111"
    site_id = a.get("siteId")
    if action == "chat_completion":
        return await gateway.chat_completion(
            tenant_id=tenant,
            scene=a.get("scene") or "chat_reply",
            messages=a.get("messages") or [],
            site_id=site_id,
            json_mode=bool(a.get("jsonMode", False)),
            temperature_override=a.get("temperatureOverride"),
            max_tokens_override=a.get("maxTokensOverride"),
        )
    if action == "chat_stream":
        events = []
        async for kind, val in gateway.chat_completion_stream(
            tenant_id=tenant,
            scene=a.get("scene") or "chat_reply",
            messages=a.get("messages") or [],
            site_id=site_id,
            temperature_override=a.get("temperatureOverride"),
            max_tokens_override=a.get("maxTokensOverride"),
        ):
            events.append([kind, val])
        return events
    if action == "embed":
        return await gateway.embed_texts(tenant, a.get("texts") or [], site_id=site_id)
    if action == "rerank":
        res = await gateway.rerank(
            tenant,
            a.get("query") or "",
            a.get("documents") or [],
            top_n=a.get("topN", 5),
            site_id=site_id,
        )
        if res is None:
            return None
        return [[i, s] for i, s in res]
    if action == "test_provider":
        return await gateway.test_provider(tenant, a.get("providerId"), a.get("testModel"))
    if action == "fetch_models":
        return await gateway.fetch_models(tenant, a.get("providerId"))
    if action == "test_embedding":
        return await gateway.test_embedding(
            tenant_id=tenant,
            provider_id=a.get("providerId"),
            model=a.get("model"),
            site_id=site_id,
        )
    if action == "invalidate":
        resolver.invalidate(a.get("tenantId"))
        return {"ok": True}
    if action == "resolve_chat_attempts":
        scene = a.get("scene") or "chat_reply"
        route, attempts = resolver.resolve_chat_attempts(tenant, scene, site_id)
        return {
            "route": {
                "scene": route.scene,
                "siteId": route.site_id,
                "enabled": route.enabled,
                "temperature": route.temperature,
                "maxTokens": route.max_tokens,
                "timeoutMs": route.timeout_ms,
                "dailyTokenLimit": route.daily_token_limit,
                "primaryProviderId": route.primary_provider.id if route.primary_provider else None,
                "primaryProviderName": route.primary_provider.name if route.primary_provider else None,
                "primaryModel": route.primary_model,
                "fallbackModel": route.fallback_model,
            },
            "attempts": [
                {
                    "providerId": p.id,
                    "providerName": p.name,
                    "providerType": p.provider_type,
                    "model": m,
                    "fallback": fb,
                }
                for p, m, fb in attempts
            ],
        }
    if action == "active_chat":
        return resolver.get_active_chat_runtime(tenant, site_id)
    if action == "active_embedding":
        return resolver.get_active_embedding_runtime(tenant, site_id)
    if action == "ai_health":
        return ai_main.health()
    if action == "doc_parse":
        from fastapi import HTTPException
        req = ai_main.ParseDocumentRequest(**(a.get("request") or {}))
        try:
            return ai_main.parse_document(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
        except HTTPException as e:
            return {"error": {"statusCode": e.status_code, "detail": e.detail}}
    if action == "doc_chunk":
        req = ai_main.ChunkDocumentRequest(**(a.get("request") or {}))
        return await ai_main.chunk_document(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "lead_clean":
        req = ai_main.LeadCleanRequest(**(a.get("request") or {}))
        return await ai_main.clean_lead(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "faq_analyze":
        req = ai_main.FaqAnalyzeRequest(**(a.get("request") or {}))
        return await ai_main.faq_analyze(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "faq_generate":
        req = ai_main.FaqFromSourceRequest(**(a.get("request") or {}))
        return await ai_main.generate_faq_from_source(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "faq_mine":
        req = ai_main.FaqMineRequest(**(a.get("request") or {}))
        return await ai_main.mine_faq_from_conversations(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "copilot_suggest":
        req = ai_main.CopilotRequest(**(a.get("request") or {}))
        return await ai_main.copilot_suggest(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "analyze_conversation":
        req = ai_main.AnalyzeConversationRequest(**(a.get("request") or {}))
        return await ai_main.analyze_conversation(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "prompt_test":
        req = ai_main.PromptTestRequest(**(a.get("request") or {}))
        return await ai_main.test_prompt_playground(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "scrub_pii":
        return scrub_pii(a.get("text") or "")
    if action == "strip_jargon":
        return ai_main._strip_frontstage_jargon(a.get("text") or "")
    if action == "detect_lead":
        return ai_main._detect_lead_contact(a.get("text") or "")
    if action == "persona_prompt":
        req = ai_main.ChatRespondRequest(**(a.get("request") or {}))
        ctx = await ai_main._prepare_chat_context(req)
        sp, messages = ai_main._build_llm_messages(req, ctx)
        return {
            "systemPrompt": sp,
            "messages": messages,
            "cfg": ctx["cfg"],
            "chunks": ctx["chunks"],
            "detectedNow": ctx["detected_now"],
            "showLeadCard": ctx["show_lead_card"],
            "citations": ctx["citations"],
            "topScore": ctx["top_score"],
            "ragEngine": ctx["rag_engine"],
            "chatMode": ctx["chat_mode"],
            "promptProfile": ctx["prompt_profile"],
            "explicitHandoff": ctx["explicit_handoff"],
            "alreadyCaptured": ctx["already_captured"],
            "hasLiveLlm": ctx["has_live_llm"],
        }
    if action == "persona_respond":
        req = ai_main.ChatRespondRequest(**(a.get("request") or {}))
        return await ai_main.chat_respond(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
    if action == "persona_stream":
        req = ai_main.ChatRespondRequest(**(a.get("request") or {}))
        resp = await ai_main.chat_stream(req, x_internal_token=ai_main.INTERNAL_API_TOKEN)
        raw_chunks = []
        async for chunk in resp.body_iterator:
            if isinstance(chunk, bytes):
                chunk = chunk.decode("utf-8")
            raw_chunks.append(chunk)
        raw = "".join(raw_chunks)
        events = []
        for block in raw.split("\n\n"):
            if not block.strip():
                continue
            ev = None
            data_lines = []
            for line in block.splitlines():
                if line.startswith("event:"):
                    ev = line[6:].strip()
                elif line.startswith("data:"):
                    data_lines.append(line[5:].strip())
            if ev is not None and data_lines:
                events.append([ev, json.loads("\n".join(data_lines))])
        return events
    if action == "rag_search":
        items, engine = await hybrid_search_chunks(
            gateway=gateway,
            tenant_id=tenant,
            query=a.get("query") or "",
            site_id=site_id,
            audience=a.get("audience"),
            top_k=a.get("topK", 5),
            include_published_faqs=a.get("includePublishedFaqs", True),
        )
        return {"items": items, "engine": engine}
    if action == "find_duplicate":
        cid, score = await find_duplicate_chunk(gateway, tenant, a.get("questionText") or "")
        return [cid, score]
    if action == "normalize":
        out, orig = normalize_embedding_1536(a.get("vector") or [])
        return {"vector": out, "origDim": orig}
    if action == "tokenize":
        return _tokenize(a.get("text") or "")
    if action == "sql":
        chunks = [c.strip() for c in (a.get("sql") or "").split(";") if c.strip()]
        with psycopg.connect(DATABASE_URL) as conn:
            with conn.cursor() as cur:
                for stmt in chunks:
                    cur.execute(stmt)
            conn.commit()
        return {"ok": True}
    if action == "sleep":
        await asyncio.sleep((a.get("ms") or 0) / 1000.0)
        return {"ok": True}
    return {"error": f"unknown action {action}"}


async def main():
    resolver = RuntimeResolver(ttl_sec=30.0)
    gateway = ProviderGateway(resolver)
    data = json.load(sys.stdin)
    is_batch = isinstance(data, list)
    actions = data if is_batch else [data]
    out = []
    for a in actions:
        out.append(await dispatch(resolver, gateway, a))
    sys.stdout.write(json.dumps(out if is_batch else out[0], ensure_ascii=False) + "\n")


asyncio.run(main())

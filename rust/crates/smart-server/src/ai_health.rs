use crate::ai_gateway::ProviderGateway;
use crate::tenant::platform_tenant_id;

pub struct AiHealth {
    pub status: String,
    pub mode: Option<String>,
}

/// Local AI runtime health report (mirrors Python /health after removing the FastAPI hop).
pub async fn local(gateway: &ProviderGateway, db_ok: bool) -> AiHealth {
    let llm_ready = if db_ok {
        gateway
            .resolver
            .has_any_configured_chat_provider(platform_tenant_id(), None)
            .await
    } else {
        false
    };
    AiHealth {
        status: if db_ok { "ok" } else { "degraded" }.to_string(),
        mode: Some(
            if llm_ready {
                "unified-llm+hybrid-rag"
            } else {
                "hybrid-rag-deterministic"
            }
            .to_string(),
        ),
    }
}

use serde::Deserialize;
use std::time::Duration;

pub struct AiHealth {
    pub status: String,
    pub mode: Option<String>,
}

#[derive(Deserialize)]
struct AiHealthBody {
    status: Option<String>,
    mode: Option<String>,
}

/// Mirrors Node AiClientService.health(): 2.5s timeout, `degraded` on non-OK, `offline` on error.
pub async fn check(http: &reqwest::Client, ai_engine_url: &str) -> AiHealth {
    let url = format!("{ai_engine_url}/health");
    let res = http
        .get(&url)
        .timeout(Duration::from_millis(2500))
        .send()
        .await;

    let Ok(resp) = res else {
        return AiHealth {
            status: "offline".to_string(),
            mode: None,
        };
    };
    if !resp.status().is_success() {
        return AiHealth {
            status: "degraded".to_string(),
            mode: None,
        };
    }
    match resp.json::<AiHealthBody>().await {
        Ok(body) => AiHealth {
            status: body.status.unwrap_or_else(|| "ok".to_string()),
            mode: body.mode,
        },
        Err(_) => AiHealth {
            status: "degraded".to_string(),
            mode: None,
        },
    }
}

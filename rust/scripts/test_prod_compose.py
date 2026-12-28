#!/usr/bin/env python3
"""Task 4.7: verify terminal production orchestration is Rust-only.

Checks:
- `docker compose -f docker-compose.yml -f docker-compose.prod.yml config` renders only
  postgres/redis/rust-api/rust-worker/gateway with no legacy api / ai-engine references
- rust-api runs the supervisor, rust-worker consumes the durable queue by default,
  gateway routes every upstream to rust-api
- root npm workspaces/scripts no longer contain the removed NestJS/FastAPI apps
- legacy apps/api & apps/ai-engine directories and systemd units are gone
"""
import json
import os
import subprocess

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))


def main():
    p = subprocess.run(
        ["docker", "compose", "-f", "docker-compose.yml", "-f", "docker-compose.prod.yml",
         "config", "--format", "json"],
        cwd=ROOT, capture_output=True, text=True,
    )
    assert p.returncode == 0, p.stderr
    raw = p.stdout
    cfg = json.loads(raw)
    services = cfg["services"]
    assert set(services.keys()) == {"postgres", "redis", "rust-api", "rust-worker", "gateway"}, list(services.keys())
    for bad in ["ai-engine", "smart-api", "apps/api", "api_node_modules", "AI_ENGINE"]:
        assert bad not in raw, f"legacy compose residue: {bad}"

    rust_api = services["rust-api"]
    assert rust_api["command"][-2:] == ["--mode", "supervisor"], rust_api.get("command")
    assert rust_api["container_name"] == "smart-rust-api"
    assert rust_api["depends_on"].keys() == {"postgres", "redis"}
    rust_worker = services["rust-worker"]
    assert rust_worker["command"][-2:] == ["--mode", "worker"]
    assert rust_worker["environment"]["JOB_QUEUE_CONSUMER_ENABLED"] == "true"
    gw_env = services["gateway"]["environment"]
    for key in ("API_UPSTREAM", "RUST_UPSTREAM", "AI_UPSTREAM"):
        assert gw_env[key] == "rust-api:3100", (key, gw_env[key])
    assert set(services["gateway"]["depends_on"].keys()) == {"postgres", "redis", "rust-api"}

    pkg = json.load(open(os.path.join(ROOT, "package.json")))
    ws = pkg["workspaces"]
    assert "apps/*" not in ws and not any("api" in w or "ai-engine" in w for w in ws), ws
    assert not any("api" in w for w in ws), ws
    scripts = pkg["scripts"]
    for bad_script in ("db:migrate", "db:seed", "dev:api", "build:api"):
        assert bad_script not in scripts, bad_script
    assert "dev:rust" in scripts and "build:rust" in scripts
    assert "typecheck --workspace=@smart/api" not in scripts["typecheck"]

    for path in ("apps/api", "apps/ai-engine", "infra/systemd/smart-ai-engine.service"):
        assert not os.path.exists(os.path.join(ROOT, path)), f"legacy path still exists: {path}"
    assert os.path.exists(os.path.join(ROOT, "rust/migrations/014_knowledge_editor_and_chunking.sql"))
    assert not os.path.exists(os.path.join(ROOT, "apps/api/src/db/migrations"))
    assert os.path.exists(os.path.join(ROOT, "infra/systemd/smart-api.service"))
    assert os.path.exists(os.path.join(ROOT, "infra/systemd/smart-worker.service"))
    for unit in ("smart-api.service", "smart-worker.service"):
        body = open(os.path.join(ROOT, "infra/systemd", unit)).read()
        assert "smart-server" in body and "node " not in body and "uvicorn" not in body, unit

    # SaaS change: product CLI, device pairing and online release endpoints are retired
    assert not os.path.exists(os.path.join(ROOT, "apps/cli")), "apps/cli must be removed"
    assert not os.path.exists(os.path.join(ROOT, "skills/smart-admin")), "skills/smart-admin must be removed"
    assert not any(w == "apps/cli" for w in ws), ws
    assert "cli" not in scripts and "build:cli" not in scripts, scripts
    nginx = open(os.path.join(ROOT, "infra/nginx/default.conf.template")).read()
    assert "/api/v1/releases/deploy" not in nginx and "/api/v1/system/deploy" not in nginx
    assert os.path.exists(os.path.join(ROOT, "rust/migrations/015_saas_multi_tenant.sql"))

    # task 5.3: terminal docs must not advertise the legacy Node/Python stack
    docs = ["README.md"]
    legacy_terms = ["NestJS", "FastAPI", "apps/api", "apps/ai-engine", "uvicorn", "Socket.IO", "端口 8100", ":8100"]
    for rel in docs:
        body = open(os.path.join(ROOT, rel)).read()
        for term in legacy_terms:
            assert term not in body, f"legacy term {term!r} still in {rel}"
    print("TERMINAL PRODUCTION ORCHESTRATION + DOCS CHECK: ALL PASS")


if __name__ == "__main__":
    main()

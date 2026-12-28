//! Tenant helpers.
//!
//! Business code must never bind the default-tenant constant directly; it uses
//! `tenant_of(actor)` for admin endpoints, the site's tenant for public
//! endpoints, or `platform_tenant_id()` for platform-owned resources
//! (AI providers, platform settings, built-in templates).

use crate::auth::Actor;
use crate::migrate::DEFAULT_TENANT_ID;

/// Tenant id of the built-in platform tenant (own sites, AI providers, built-in prompts,
/// platform settings).
pub fn platform_tenant_id() -> &'static str {
    DEFAULT_TENANT_ID
}

/// Tenant of an authenticated actor. Platform staff resolve to the platform tenant.
pub fn tenant_of(actor: &Actor) -> &str {
    actor.tenant_id.as_str()
}

/// True when the actor belongs to the platform tenant.
pub fn is_platform_tenant(actor: &Actor) -> bool {
    actor.tenant_kind == "platform"
}

/// Platform operations authorization: a real admin account, active, password already
/// changed, platform tenant, role `super_admin` or `ops`.
pub fn is_platform_ops(actor: &Actor) -> bool {
    actor.actor_type == "admin"
        && !actor.must_change_password
        && actor.tenant_kind == "platform"
        && matches!(actor.role.as_str(), "super_admin" | "ops")
}

/// Customer tenant owner (or platform staff acting on the platform tenant).
pub fn require_tenant_owner_role(actor: &Actor) -> Result<(), crate::error::ApiError> {
    if is_platform_tenant(actor) {
        return Ok(());
    }
    if actor.role == "tenant_owner" {
        return Ok(());
    }
    Err(crate::error::ApiError::Forbidden(
        "该操作仅客户管理员可执行".into(),
    ))
}

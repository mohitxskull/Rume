//! Attribute-based access control policies and combinators.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::auth::error::AuthError;
use crate::auth::identity::AuthUser;
use crate::auth::session::BoxFuture;

/// Request/resource attribute context evaluated by [`AbacPolicy`].
#[derive(Debug, Clone)]
pub struct AbacContext {
    /// Authenticated user.
    pub user: AuthUser,
    /// Optional resolved tenant ID.
    pub tenant_id: Option<String>,
    /// Requested action (e.g. `"read"`, `"write"`, `"delete"`).
    pub action: String,
    /// Target resource type (e.g. `"invoice"`).
    pub resource_type: String,
    /// Optional target resource ID.
    pub resource_id: Option<String>,
    /// Arbitrary request/resource attributes.
    pub attributes: BTreeMap<String, String>,
}

/// Async attribute-based access control policy.
pub trait AbacPolicy: Send + Sync + 'static {
    /// Evaluates whether access should be granted for `ctx`.
    fn evaluate<'a>(&'a self, ctx: &'a AbacContext) -> BoxFuture<'a, Result<bool, AuthError>>;
}

/// Combinator that grants access only if **all** inner policies return `Ok(true)`.
#[derive(Default)]
pub struct AllOfPolicy {
    policies: Vec<Arc<dyn AbacPolicy>>,
}

impl std::fmt::Debug for AllOfPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AllOfPolicy")
            .field("count", &self.policies.len())
            .finish()
    }
}

impl AllOfPolicy {
    /// Creates an [`AllOfPolicy`] from the given inner policies.
    pub fn new(policies: Vec<Arc<dyn AbacPolicy>>) -> Self {
        Self { policies }
    }
}

impl AbacPolicy for AllOfPolicy {
    fn evaluate<'a>(&'a self, ctx: &'a AbacContext) -> BoxFuture<'a, Result<bool, AuthError>> {
        Box::pin(async move {
            // Why: fail closed when no inner policies are configured rather than
            // vacuously granting access (`RC-27`).
            if self.policies.is_empty() {
                return Ok(false);
            }
            for policy in &self.policies {
                if !policy.evaluate(ctx).await? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }
}

/// Combinator that grants access if **any** inner policy returns `Ok(true)`.
#[derive(Default)]
pub struct AnyOfPolicy {
    policies: Vec<Arc<dyn AbacPolicy>>,
}

impl std::fmt::Debug for AnyOfPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyOfPolicy")
            .field("count", &self.policies.len())
            .finish()
    }
}

impl AnyOfPolicy {
    /// Creates an [`AnyOfPolicy`] from the given inner policies.
    pub fn new(policies: Vec<Arc<dyn AbacPolicy>>) -> Self {
        Self { policies }
    }
}

impl AbacPolicy for AnyOfPolicy {
    fn evaluate<'a>(&'a self, ctx: &'a AbacContext) -> BoxFuture<'a, Result<bool, AuthError>> {
        Box::pin(async move {
            for policy in &self.policies {
                if policy.evaluate(ctx).await? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
}

/// Dynamic permission check backed by a live [`RoleStore`].

#[cfg(test)]
mod tests {
    use super::*;

    struct AttrEqPolicy {
        key: String,
        expected: String,
    }

    impl AbacPolicy for AttrEqPolicy {
        fn evaluate<'a>(&'a self, ctx: &'a AbacContext) -> BoxFuture<'a, Result<bool, AuthError>> {
            Box::pin(async move { Ok(ctx.attributes.get(&self.key) == Some(&self.expected)) })
        }
    }

    #[tokio::test]
    async fn abac_policy_combinators_all_of_and_any_of_evaluate_attributes() {
        let p_env = Arc::new(AttrEqPolicy {
            key: "env".into(),
            expected: "prod".into(),
        });
        let p_region = Arc::new(AttrEqPolicy {
            key: "region".into(),
            expected: "us-east".into(),
        });

        let all = AllOfPolicy::new(vec![p_env.clone(), p_region.clone()]);
        let any = AnyOfPolicy::new(vec![p_env, p_region]);

        let mut attrs = BTreeMap::new();
        attrs.insert("env".into(), "prod".into());
        let ctx_partial = AbacContext {
            user: AuthUser::new("u1"),
            tenant_id: None,
            action: "read".into(),
            resource_type: "secret".into(),
            resource_id: None,
            attributes: attrs.clone(),
        };

        assert!(!all.evaluate(&ctx_partial).await.unwrap());
        assert!(any.evaluate(&ctx_partial).await.unwrap());

        attrs.insert("region".into(), "us-east".into());
        let ctx_full = AbacContext {
            attributes: attrs,
            ..ctx_partial
        };
        assert!(all.evaluate(&ctx_full).await.unwrap());

        // Empty AllOfPolicy and AnyOfPolicy must both fail closed.
        let empty_all = AllOfPolicy::new(vec![]);
        let empty_any = AnyOfPolicy::new(vec![]);
        assert!(!empty_all.evaluate(&ctx_full).await.unwrap());
        assert!(!empty_any.evaluate(&ctx_full).await.unwrap());
    }
}

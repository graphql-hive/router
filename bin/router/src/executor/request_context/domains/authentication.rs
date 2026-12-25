use std::collections::HashSet;

use serde::ser::SerializeMap;
use sonic_rs::{JsonValueTrait, Value};

use crate::pipeline::authorization::metadata::AuthorizationMetadata;
use crate::pipeline::authorization::user_auth_context::UserAuthContext;
use crate::plugins::hooks;

use super::super::api::plugin::{RequestContextPluginRead, RequestContextPluginWrite};
use super::super::deser::RequestContextValueExt;
use super::RequestContextDomain;
use super::RequestContextError;

/// Hooks that run before authorization, so what a plugin sets there is what `@authenticated`
/// and `@requiresScopes` are checked against
pub trait CanWriteAuthentication {}

impl CanWriteAuthentication for hooks::OnHttpRequest {}
impl CanWriteAuthentication for hooks::OnGraphqlParams {}
impl CanWriteAuthentication for hooks::OnGraphqlParse {}
impl CanWriteAuthentication for hooks::OnGraphqlValidation {}
impl CanWriteAuthentication for hooks::OnGraphqlAnalysis {}
impl CanWriteAuthentication for hooks::OnWebSocketConnectionInit {}

pub(crate) const JWT_SCOPES_KEY: &str = "hive::authentication::jwt_scopes";
pub(crate) const JWT_STATUS_KEY: &str = "hive::authentication::jwt_status";

/// Context domain for authentication state.
#[derive(Debug, Clone, Default)]
pub struct AuthenticationContext {
    /// The authenticated user's scopes: from the JWT, or set by a plugin.
    pub jwt_scopes: Option<HashSet<String>>,
    /// Authentication status. If `Some(true)`, the request has been verified as authenticated,
    /// by the JWT module or by a plugin.
    pub jwt_status: Option<bool>,
    /// A plugin or a coprocessor set the state, so the JWT module's result doesn't replace it
    pub(crate) set_by_extension: bool,
}

impl AuthenticationContext {
    fn set_status_value(&mut self, value: Value) -> Result<(), RequestContextError> {
        self.jwt_status = if value.is_null() {
            None
        } else {
            Some(value.expect_bool(JWT_STATUS_KEY, "boolean or null")?)
        };
        self.set_by_extension = true;
        Ok(())
    }

    fn set_scopes_value(&mut self, value: Value) -> Result<(), RequestContextError> {
        if value.is_null() {
            self.jwt_scopes = None;
            self.set_by_extension = true;
            return Ok(());
        }
        let array = value.expect_array(JWT_SCOPES_KEY, "array of strings or null")?;
        let mut scopes = HashSet::with_capacity(array.len());
        for item in array {
            scopes.insert(
                item.expect_str(JWT_SCOPES_KEY, "array of strings or null")?
                    .to_string(),
            );
        }
        self.jwt_scopes = Some(scopes);
        self.set_by_extension = true;
        Ok(())
    }

    /// What authorization checks `@authenticated` and `@requiresScopes` against
    pub(crate) fn user_auth_context(
        &self,
        auth_metadata: &AuthorizationMetadata,
    ) -> UserAuthContext {
        UserAuthContext::new(
            self.jwt_status == Some(true),
            self.jwt_scopes.iter().flatten().map(String::as_str),
            auth_metadata,
        )
    }
}

/// A read-only view of authentication state for plugins.
pub struct RequestContextAuthenticationRead<'a> {
    context: &'a AuthenticationContext,
}

impl RequestContextAuthenticationRead<'_> {
    /// Returns the authenticated user's scopes if present.
    pub fn jwt_scopes(&self) -> Option<&HashSet<String>> {
        self.context.jwt_scopes.as_ref()
    }

    /// Returns the authentication status if known.
    pub fn jwt_status(&self) -> Option<&bool> {
        self.context.jwt_status.as_ref()
    }
}

/// A writable interface for the authentication state for plugins: for requests the plugin
/// authenticates itself, like a session cookie it decrypts, without a JWT.
pub struct RequestContextAuthenticationWrite<'a> {
    context: &'a mut AuthenticationContext,
}

impl RequestContextAuthenticationWrite<'_> {
    /// Marks the request as authenticated, with these scopes for `@requiresScopes`. It replaces
    /// what the JWT module found, if it's on.
    ///
    /// Inbound deduplication compares the operation and selected headers, not plugin authentication,
    /// so clients with different scopes can share a response. Call `add_inbound_dedupe_partition`
    /// in `on_graphql_params` with a hash of what makes responses differ, such as the user's ID
    /// or scopes.
    pub fn set_authenticated<S: Into<String>>(
        &mut self,
        scopes: impl IntoIterator<Item = S>,
    ) -> &mut Self {
        self.context.jwt_status = Some(true);
        self.context.jwt_scopes = Some(scopes.into_iter().map(Into::into).collect());
        self.context.set_by_extension = true;
        self
    }

    /// Marks the request as not authenticated, even with a valid JWT
    pub fn set_unauthenticated(&mut self) -> &mut Self {
        self.context.jwt_status = Some(false);
        self.context.jwt_scopes = None;
        self.context.set_by_extension = true;
        self
    }
}

impl<Hook: CanWriteAuthentication> RequestContextPluginWrite<'_, Hook> {
    /// Returns the authentication write API.
    /// Only available in hooks that implement `CanWriteAuthentication`.
    pub fn authentication(&mut self) -> RequestContextAuthenticationWrite<'_> {
        RequestContextAuthenticationWrite {
            context: &mut self.context.authentication,
        }
    }
}

impl<Hook> RequestContextPluginRead<Hook> {
    /// Returns the authentication read API.
    pub fn authentication(&self) -> RequestContextAuthenticationRead<'_> {
        RequestContextAuthenticationRead {
            context: &self.snapshot.authentication,
        }
    }
}

impl RequestContextDomain for AuthenticationContext {
    const DOMAIN_PREFIX: &'static str = "hive::authentication::";

    // a coprocessor authenticates the request: `jwt_status: true` with its `jwt_scopes`, before
    // authorization runs (the `router.request`, `graphql.request` and `graphql.analysis` stages)
    fn set_key_value(&mut self, key: &str, value: Value) -> Result<(), RequestContextError> {
        match key {
            JWT_SCOPES_KEY => self.set_scopes_value(value),
            JWT_STATUS_KEY => self.set_status_value(value),
            _ => self.unknown_key(key),
        }
    }

    super::impl_domain_serde!(
        JWT_SCOPES_KEY => jwt_scopes,
        JWT_STATUS_KEY => jwt_status,
    );
}

use std::{
    any::{Any, TypeId},
    ops::{Deref, DerefMut},
    sync::Arc,
};

use dashmap::{
    mapref::one::{Ref, RefMut},
    DashMap,
};
use ntex::router::Path;
use ntex::url::Url;
use ntex::{http::HeaderMap, web::HttpRequest};

use crate::executor::plugin_trait::RouterPluginBoxed;
use crate::executor::request_context::SharedRequestContext;

pub struct RouterHttpRequest<'req> {
    pub uri: &'req Url,
    pub method: &'req http::Method,
    pub version: http::Version,
    pub headers: &'req HeaderMap,
    pub path: &'req str,
    pub query_string: &'req str,
    pub match_info: &'req Path<Url>,
}

impl<'a> From<&'a HttpRequest> for RouterHttpRequest<'a> {
    fn from(req: &'a HttpRequest) -> Self {
        RouterHttpRequest {
            uri: req.uri(),
            method: req.method(),
            version: req.version(),
            headers: req.headers(),
            match_info: req.match_info(),
            query_string: req.query_string(),
            path: req.path(),
        }
    }
}

/// Stores typed plugin data. Each WebSocket operation can read entries from the HTTP
/// upgrade and `on_websocket_connection_init` with [`Self::get_ref`]. Inserts and
/// mutable lookups only affect the current operation.
#[derive(Default)]
pub struct PluginContext {
    inner: DashMap<TypeId, Box<dyn Any + Send + Sync>>,
    parent: Option<Arc<PluginContext>>,
}

/// Extra partition component contributed by a plugin, mixed into the router's inbound
/// (query/subscription) dedupe fingerprint. See [`PluginContext::add_inbound_dedupe_partition`].
struct DedupePartition(u64);

pub struct PluginContextRefEntry<'a, T> {
    pub entry: Ref<'a, TypeId, Box<dyn Any + Send + Sync>>,
    phantom: std::marker::PhantomData<T>,
}

impl<'a, T: Any + Send + Sync> AsRef<T> for PluginContextRefEntry<'a, T> {
    fn as_ref(&self) -> &T {
        let boxed_any = self.entry.value();
        boxed_any
            .downcast_ref::<T>()
            .expect("type mismatch in PluginContextRefEntry")
    }
}

impl<'a, T: Any + Send + Sync> Deref for PluginContextRefEntry<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

pub struct PluginContextMutEntry<'a, T> {
    pub entry: RefMut<'a, TypeId, Box<dyn Any + Send + Sync>>,
    phantom: std::marker::PhantomData<T>,
}

impl<'a, T: Any + Send + Sync> AsRef<T> for PluginContextMutEntry<'a, T> {
    fn as_ref(&self) -> &T {
        let boxed_any = self.entry.value();
        boxed_any
            .downcast_ref::<T>()
            .expect("type mismatch in PluginContextMutEntry")
    }
}

impl<'a, T: Any + Send + Sync> Deref for PluginContextMutEntry<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl<'a, T: Any + Send + Sync> AsMut<T> for PluginContextMutEntry<'a, T> {
    fn as_mut(&mut self) -> &mut T {
        let boxed_any = self.entry.value_mut();
        boxed_any
            .downcast_mut::<T>()
            .expect("type mismatch in PluginContextMutEntry")
    }
}

impl<'a, T: Any + Send + Sync> DerefMut for PluginContextMutEntry<'a, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.as_mut()
    }
}

impl PluginContext {
    pub(crate) fn with_parent(parent: Arc<Self>) -> Self {
        Self {
            parent: Some(parent),
            ..Default::default()
        }
    }

    /// Check if the context contains an entry of type T.
    ///
    /// This can be used by plugins to check for the presence of other plugins' context entries before trying to access them.
    ///
    /// Example:
    /// ```
    /// struct ContextData {
    ///     pub greetings: String
    /// }
    ///
    /// if payload.context.contains::<ContextData>() {
    ///     /// safe to access ContextData entry
    /// }
    /// ```
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        self.get_ref::<T>().is_some()
    }
    /// Insert a value of type T into the context.
    /// If an entry of that type already exists, it will be replaced and the old value will be returned.
    /// An inherited entry is hidden, not replaced or returned.
    ///
    /// Example:
    /// ```
    /// struct ContextData {
    ///     pub greetings: String
    /// }
    ///
    /// let context_data = ContextData {
    ///     greetings: "Hello from context!".to_string()
    /// };
    ///
    /// payload.context.insert(context_data);
    ///
    /// ```
    pub fn insert<T: Any + Send + Sync>(&self, value: T) -> Option<Box<T>> {
        let type_id = TypeId::of::<T>();
        self.inner
            .insert(type_id, Box::new(value))
            .and_then(|boxed_any| boxed_any.downcast::<T>().ok())
    }
    /// Get an immutable reference to the entry of type T in the context, if it exists.
    /// If no entry of that type exists, None is returned.
    ///
    /// Example:
    /// ```
    /// struct ContextData {
    ///     pub greetings: String
    /// }
    ///
    /// let context_data = ContextData {
    ///     greetings: "Hello from context!".to_string()
    /// };
    ///
    /// payload.context.insert(context_data);
    ///
    /// let context_data_entry = payload.context.get_ref::<ContextData>();
    /// if let Some(ref context_data) = context_data_entry {
    ///    println!("{}", context_data.greetings); // prints "Hello from context!"
    /// }
    /// ```
    pub fn get_ref<'a, T: Any + Send + Sync>(&'a self) -> Option<PluginContextRefEntry<'a, T>> {
        let type_id = TypeId::of::<T>();
        self.inner
            .get(&type_id)
            .map(|entry| PluginContextRefEntry {
                entry,
                phantom: std::marker::PhantomData,
            })
            .or_else(|| self.parent.as_ref()?.get_ref())
    }
    /// Get a mutable reference to the entry of type T in the context, if it exists.
    /// Entries inherited from the WebSocket connection are only available through [`Self::get_ref`].
    /// If no entry of that type exists, None is returned.
    ///
    /// Example:
    /// ```
    /// struct ContextData {
    ///   pub greetings: String
    /// }
    ///
    /// let context_data = ContextData {
    ///   greetings: "Hello from context!".to_string()
    /// };
    ///
    /// payload.context.insert(context_data);
    ///
    /// if let Some(mut context_data_entry) = payload.context.get_mut::<ContextData>() {
    ///    context_data_entry.greetings = "Hello from mutable reference!".to_string();
    /// }
    /// ```
    pub fn get_mut<'a, T: Any + Send + Sync>(&'a self) -> Option<PluginContextMutEntry<'a, T>> {
        let type_id = TypeId::of::<T>();
        self.inner
            .get_mut(&type_id)
            .map(|entry| PluginContextMutEntry {
                entry,
                phantom: std::marker::PhantomData,
            })
    }

    /// Adds an extra partition component to the router's inbound (query/subscription) dedupe
    /// fingerprint: requests with different partitions never share an in-flight response.
    pub(crate) fn add_inbound_dedupe_partition(&self, partition: u64) {
        self.insert(DedupePartition(partition));
    }

    pub(crate) fn inbound_dedupe_partition(&self) -> Option<u64> {
        self.get_ref::<DedupePartition>().map(|p| p.0)
    }
}

pub struct PluginRequestState<'req> {
    pub plugins: Arc<Vec<RouterPluginBoxed>>,
    pub router_http_request: RouterHttpRequest<'req>,
    pub context: Arc<PluginContext>,
    pub request_context: SharedRequestContext,
}

/// A `PluginRequestState` that owns its copy of the request, for work that outlives the
/// request handler, like the deferred parts of a response.
pub struct OwnedPluginRequestState {
    plugins: Arc<Vec<RouterPluginBoxed>>,
    context: Arc<PluginContext>,
    request_context: SharedRequestContext,
    uri: Url,
    method: http::Method,
    version: http::Version,
    headers: HeaderMap,
    path: String,
    query_string: String,
    match_info: Path<Url>,
}

impl From<&PluginRequestState<'_>> for OwnedPluginRequestState {
    fn from(state: &PluginRequestState<'_>) -> Self {
        let request = &state.router_http_request;
        Self {
            plugins: state.plugins.clone(),
            context: state.context.clone(),
            request_context: state.request_context.clone(),
            uri: request.uri.clone(),
            method: request.method.clone(),
            version: request.version,
            headers: request.headers.clone(),
            path: request.path.to_string(),
            query_string: request.query_string.to_string(),
            match_info: request.match_info.clone(),
        }
    }
}

impl OwnedPluginRequestState {
    pub fn borrow(&self) -> PluginRequestState<'_> {
        PluginRequestState {
            plugins: self.plugins.clone(),
            router_http_request: RouterHttpRequest {
                uri: &self.uri,
                method: &self.method,
                version: self.version,
                headers: &self.headers,
                path: &self.path,
                query_string: &self.query_string,
                match_info: &self.match_info,
            },
            context: self.context.clone(),
            request_context: self.request_context.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn inserts_and_gets_immut_ref() {
        use super::PluginContext;

        struct TestCtx {
            pub value: u32,
        }

        let ctx = PluginContext::default();
        ctx.insert(TestCtx { value: 42 });

        let ctx_ref: &TestCtx = &ctx.get_ref().unwrap();
        assert_eq!(ctx_ref.value, 42);
    }

    #[test]
    fn operation_shadows_connection_entries_without_mutating_them() {
        use super::{Arc, PluginContext};

        let connection = Arc::new(PluginContext::default());
        connection.insert(1u32);
        connection.add_inbound_dedupe_partition(10);
        let operation = PluginContext::with_parent(connection.clone());
        assert!(operation.contains::<u32>());
        assert_eq!(*operation.get_ref::<u32>().unwrap(), 1);
        assert!(operation.get_mut::<u32>().is_none());
        assert_eq!(operation.inbound_dedupe_partition(), Some(10));

        assert!(operation.insert(2u32).is_none());
        *operation.get_mut::<u32>().unwrap() = 3;
        operation.add_inbound_dedupe_partition(20);
        assert_eq!(*operation.get_ref::<u32>().unwrap(), 3);
        assert_eq!(operation.inbound_dedupe_partition(), Some(20));
        assert_eq!(*connection.get_ref::<u32>().unwrap(), 1);
        assert_eq!(connection.inbound_dedupe_partition(), Some(10));
    }

    #[test]
    fn inserts_and_mutates_with_mut_ref() {
        use super::PluginContext;

        struct TestCtx {
            pub value: u32,
        }

        let ctx = PluginContext::default();
        ctx.insert(TestCtx { value: 42 });

        {
            let ctx_mut: &mut TestCtx = &mut ctx.get_mut().unwrap();
            ctx_mut.value = 100;
        }

        let ctx_ref: &TestCtx = &ctx.get_ref().unwrap();
        assert_eq!(ctx_ref.value, 100);
    }
}

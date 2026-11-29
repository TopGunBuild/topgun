//! Network module with deferred startup lifecycle.
//!
//! Implements the deferred startup pattern: `new()` creates resources,
//! `start()` binds the TCP listener, and `serve()` starts accepting
//! connections. This separation allows the rest of the application to
//! configure shared state (e.g., cluster, storage) between `start()` and
//! `serve()`.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::config::NetworkConfig;
use super::connection::{ConnectionRegistry, OutboundMessage};
use super::handlers::admin::{
    auth_status, cancel_vector_index_optimize_handler, cluster_status, create_index, create_policy,
    create_vector_index, delete_policy, delete_tenant, get_settings, index_backfill_status,
    list_indexes, list_maps, list_policies, list_vector_indexes, load_vector_descriptors, login,
    optimize_vector_index_handler, remove_index_handler, remove_vector_index_handler,
    server_status, update_settings, vector_index_status,
};
use super::handlers::auth_provider::{
    AuthProvider, AuthProviderConfig, HmacProvider, JwksProvider, OidcProvider,
};
use super::handlers::{
    health_handler, http_sync_handler, liveness_handler, metrics_handler, readiness_handler,
    refresh_handler, token_exchange_handler, ws_upgrade_handler, AppState,
};
use super::middleware::build_http_layers;
use super::openapi::openapi_json;
use super::rate_limit::trusted_forwarded_ip;
use super::shutdown::ShutdownController;
use crate::cluster::state::ClusterState;
use crate::service::config::ServerConfig;
use crate::service::domain::index::mutation_observer::IndexObserverFactory;
use crate::service::domain::index::vector_index::rebuild_from_store;
use crate::service::middleware::ObservabilityHandle;
use crate::service::policy::PolicyStore;
use crate::storage::factory::RecordStoreFactory;
use arc_swap::ArcSwap;
use axum::routing::{delete, get, post};
use axum::Router;
use tokio::net::{TcpListener, TcpStream};
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::key_extractor::{KeyExtractor, PeerIpKeyExtractor};
use tower_governor::GovernorLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};

/// Manages the full HTTP/WebSocket server lifecycle.
///
/// Follows the deferred startup pattern:
/// 1. `new()` -- allocates shared state (registry, shutdown controller)
/// 2. `start()` -- binds TCP listener to the configured address
/// 3. `serve()` -- begins accepting connections until shutdown is signalled
///
/// The registry and shutdown controller are shared via `Arc` so other
/// modules (cluster, storage) can reference them after construction.
pub struct NetworkModule {
    config: NetworkConfig,
    listener: Option<TcpListener>,
    registry: Arc<ConnectionRegistry>,
    shutdown: Arc<ShutdownController>,
    observability: Option<Arc<ObservabilityHandle>>,
    cluster_state: Option<Arc<ClusterState>>,
    store_factory: Option<Arc<RecordStoreFactory>>,
    server_config: Option<Arc<ArcSwap<ServerConfig>>>,
    policy_store: Option<Arc<dyn PolicyStore>>,
    index_observer_factory: Option<Arc<IndexObserverFactory>>,
    lock_registry: Option<Arc<crate::service::domain::LockRegistry>>,
    topic_registry: Option<Arc<crate::service::domain::messaging::TopicRegistry>>,
    counter_registry: Option<Arc<crate::service::domain::counter::CounterRegistry>>,
    query_registry: Option<Arc<crate::service::domain::query::QueryRegistry>>,
    journal_store: Option<Arc<crate::service::domain::journal::JournalStore>>,
    search_registry: Option<
        Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::SearchSubscription,
            >,
        >,
    >,
    hybrid_search_registry: Option<
        Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::HybridSearchSubscription,
            >,
        >,
    >,
}

impl NetworkModule {
    /// Creates a new network module without binding any port.
    ///
    /// The registry and shutdown controller are allocated immediately so
    /// they can be shared with other modules before the server starts.
    #[must_use]
    pub fn new(config: NetworkConfig) -> Self {
        Self {
            config,
            listener: None,
            registry: Arc::new(ConnectionRegistry::new()),
            shutdown: Arc::new(ShutdownController::new()),
            observability: None,
            cluster_state: None,
            store_factory: None,
            server_config: None,
            policy_store: None,
            index_observer_factory: None,
            lock_registry: None,
            topic_registry: None,
            counter_registry: None,
            query_registry: None,
            journal_store: None,
            search_registry: None,
            hybrid_search_registry: None,
        }
    }

    /// Configures the observability handle for the `/metrics` endpoint.
    ///
    /// Call this after `new()` and before `start()` to enable Prometheus metrics
    /// scraping at `GET /metrics`.  When not called, the `/metrics` endpoint
    /// returns an empty 200 response (graceful degradation).
    pub fn set_observability(&mut self, handle: Arc<ObservabilityHandle>) {
        self.observability = Some(handle);
    }

    /// Configures the cluster state for the admin cluster status endpoint.
    pub fn set_cluster_state(&mut self, state: Arc<ClusterState>) {
        self.cluster_state = Some(state);
    }

    /// Configures the record store factory for the admin maps endpoint.
    pub fn set_store_factory(&mut self, factory: Arc<RecordStoreFactory>) {
        self.store_factory = Some(factory);
    }

    /// Configures the hot-reloadable server config for admin settings endpoints.
    pub fn set_server_config(&mut self, config: Arc<ArcSwap<ServerConfig>>) {
        self.server_config = Some(config);
    }

    /// Configures the policy store for permission policy admin endpoints.
    pub fn set_policy_store(&mut self, store: Arc<dyn PolicyStore>) {
        self.policy_store = Some(store);
    }

    /// Configures the index observer factory for admin index management endpoints.
    pub fn set_index_observer_factory(&mut self, factory: Arc<IndexObserverFactory>) {
        self.index_observer_factory = Some(factory);
    }

    /// Configures the lock registry for session disconnect cleanup.
    ///
    /// When set, active lock leases held by a disconnecting session are released.
    /// Consumers that do not use distributed locks can omit this call.
    pub fn set_lock_registry(&mut self, registry: Arc<crate::service::domain::LockRegistry>) {
        self.lock_registry = Some(registry);
    }

    /// Configures the topic registry for session disconnect cleanup.
    ///
    /// When set, topic subscriptions held by a disconnecting session are cleaned up.
    /// Consumers that do not use pub/sub topics can omit this call.
    pub fn set_topic_registry(
        &mut self,
        registry: Arc<crate::service::domain::messaging::TopicRegistry>,
    ) {
        self.topic_registry = Some(registry);
    }

    /// Configures the counter registry for session disconnect cleanup.
    ///
    /// When set, counter state held by a disconnecting session is released.
    /// Consumers that do not use counters can omit this call.
    pub fn set_counter_registry(
        &mut self,
        registry: Arc<crate::service::domain::counter::CounterRegistry>,
    ) {
        self.counter_registry = Some(registry);
    }

    /// Configures the live-query registry for session disconnect cleanup.
    ///
    /// When set, standing query subscriptions held by a disconnecting session
    /// are unregistered. Consumers that do not use live queries can omit this call.
    pub fn set_query_registry(
        &mut self,
        registry: Arc<crate::service::domain::query::QueryRegistry>,
    ) {
        self.query_registry = Some(registry);
    }

    /// Configures the journal store for session disconnect cleanup.
    ///
    /// When set, journal subscriptions held by a disconnecting session are
    /// removed. Consumers that do not use the journal can omit this call.
    pub fn set_journal_store(&mut self, store: Arc<crate::service::domain::journal::JournalStore>) {
        self.journal_store = Some(store);
    }

    /// Configures the text-search registry for session disconnect cleanup.
    ///
    /// When set, standing search subscriptions held by a disconnecting session
    /// are unregistered. Consumers that do not use live search can omit this call.
    pub fn set_search_registry(
        &mut self,
        registry: Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::SearchSubscription,
            >,
        >,
    ) {
        self.search_registry = Some(registry);
    }

    /// Configures the hybrid-search registry for session disconnect cleanup.
    ///
    /// When set, standing hybrid-search subscriptions held by a disconnecting
    /// session are unregistered. Consumers that do not use live hybrid search
    /// can omit this call.
    pub fn set_hybrid_search_registry(
        &mut self,
        registry: Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::HybridSearchSubscription,
            >,
        >,
    ) {
        self.hybrid_search_registry = Some(registry);
    }

    /// Returns a shared reference to the connection registry.
    ///
    /// Other modules use this to inspect or broadcast to active connections.
    #[must_use]
    pub fn registry(&self) -> Arc<ConnectionRegistry> {
        Arc::clone(&self.registry)
    }

    /// Returns a shared reference to the shutdown controller.
    ///
    /// Other modules use this to check health state or trigger shutdown.
    #[must_use]
    pub fn shutdown_controller(&self) -> Arc<ShutdownController> {
        Arc::clone(&self.shutdown)
    }

    /// Assembles the axum router with all routes and middleware.
    ///
    /// Routes:
    /// - `GET /health` -- detailed health JSON
    /// - `GET /health/live` -- Kubernetes liveness probe
    /// - `GET /health/ready` -- Kubernetes readiness probe
    /// - `GET /ws` -- WebSocket upgrade
    /// - `POST /sync` -- HTTP sync endpoint (`MsgPack`)
    /// - `GET /metrics` -- Prometheus metrics endpoint
    pub fn build_router(&self) -> Router {
        build_app(
            self.config.clone(),
            Arc::clone(&self.registry),
            Arc::clone(&self.shutdown),
            AppServices {
                observability: self.observability.clone(),
                cluster_state: self.cluster_state.clone(),
                store_factory: self.store_factory.clone(),
                server_config: self.server_config.clone(),
                policy_store: self.policy_store.clone(),
                index_observer_factory: self.index_observer_factory.clone(),
                // build_router is used in tests and skips the serve() startup path;
                // provide a fresh empty map (no startup rebuild occurs in this path).
                backfill_progress: Arc::new(dashmap::DashMap::new()),
                // build_router does not have access to domain service registries;
                // caller must wire them via AppState after the fact if needed.
                lock_registry: None,
                topic_registry: None,
                counter_registry: None,
                query_registry: None,
                journal_store: None,
                search_registry: None,
                hybrid_search_registry: None,
            },
        )
    }

    /// Binds the TCP listener to the configured host and port.
    ///
    /// Returns the actual bound port, which may differ from the configured
    /// port when port 0 is used (OS-assigned ephemeral port).
    ///
    /// # Errors
    ///
    /// Returns an error if the address cannot be bound (e.g., port in use).
    pub async fn start(&mut self) -> anyhow::Result<u16> {
        let addr = format!("{}:{}", self.config.host, self.config.port);
        let listener = TcpListener::bind(&addr).await?;
        let port = listener.local_addr()?.port();

        info!("TCP listener bound to {}:{}", self.config.host, port);

        self.listener = Some(listener);
        Ok(port)
    }

    /// Starts serving connections until the shutdown signal fires.
    ///
    /// Consumes `self` because the listener is moved into the server.
    /// Panics if `start()` was not called first.
    ///
    /// After the shutdown signal:
    /// 1. Health state transitions to Draining
    /// 2. All connections receive a Close frame
    /// 3. Waits up to 30 seconds for in-flight requests to complete
    /// 4. Health state transitions to Stopped
    ///
    /// # Errors
    ///
    /// Returns an error if the server encounters a fatal I/O error.
    ///
    /// # Panics
    ///
    /// Panics if `start()` was not called before `serve()`.
    #[allow(clippy::too_many_lines)]
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let listener = self
            .listener
            .expect("start() must be called before serve()");
        let registry = self.registry;
        let shutdown_ctrl = self.shutdown;
        let mut config = self.config;

        // Extract TLS config before consuming config into the router,
        // since build_app takes ownership of config.
        let tls = config.tls.take();
        let observability = self.observability.clone();

        // Capture reaper tunables before `config` is moved into `build_app`.
        let reaper_config = super::reaper::ReaperConfig::from(&config.connection);

        // Allocate the backfill progress map BEFORE rebuild_from_store so that
        // progress entries written during startup rebuild are visible immediately
        // after set_ready(). The same Arc is threaded into AppState below.
        // There must be exactly one Arc<DashMap> for backfill progress — this is it.
        let backfill_progress: Arc<
            dashmap::DashMap<
                (String, String),
                Arc<crate::network::handlers::admin_types::BackfillProgress>,
            >,
        > = Arc::new(dashmap::DashMap::new());

        // Rebuild vector indexes from persisted records before serving requests.
        // This must complete before set_ready() so that VECTOR_SEARCH requests
        // are not served against empty indexes during the startup window.
        if let (Some(ref index_factory), Some(ref store_factory)) =
            (&self.index_observer_factory, &self.store_factory)
        {
            rebuild_from_store(
                index_factory,
                store_factory,
                &load_vector_descriptors(
                    &crate::network::handlers::admin::vector_index_path_from_env(),
                ),
                &backfill_progress,
            )
            .await;
        }

        // Mirror the vector rebuild for scalar (Hash / Navigable / Inverted) indexes.
        // Runs synchronously before set_ready() so that queries arriving immediately
        // after readiness see populated indexes instead of empty-state false negatives.
        let mut scalar_count: usize = 0;
        if let (Some(ref index_factory), Some(ref store_factory)) =
            (&self.index_observer_factory, &self.store_factory)
        {
            let scalar_path = std::path::PathBuf::from(
                std::env::var("TOPGUN_INDEX_PATH")
                    .unwrap_or_else(|_| "./scalar_indexes.json".to_string()),
            );
            let descriptors =
                crate::network::handlers::admin::load_scalar_descriptors(&scalar_path);
            scalar_count = descriptors.len();
            if scalar_count > 0 {
                let specs: Vec<crate::service::domain::index::scalar_rebuild::ScalarRebuildSpec> =
                    descriptors
                        .into_iter()
                        .map(
                            |d| crate::service::domain::index::scalar_rebuild::ScalarRebuildSpec {
                                map_name: d.map_name,
                                attribute: d.attribute,
                                index_type: d.index_type,
                            },
                        )
                        .collect();
                crate::service::domain::index::scalar_rebuild::rebuild_scalar_from_store(
                    index_factory,
                    store_factory,
                    &specs,
                    &backfill_progress,
                )
                .await;
            }
        }
        // Emit the boot-log line UNCONDITIONALLY — even if either factory is None,
        // operators grepping `topgun_server::bootstrap` for the boot fingerprint must
        // see the line with `count=0` rather than a silent no-emit. Symmetric with the
        // topgun-server path's unconditional emission.
        tracing::info!(
            target: "topgun_server::bootstrap",
            count = scalar_count,
            "scalar index restore complete"
        );

        // set_ready() is called AFTER rebuild_from_store() awaits to completion,
        // ensuring all startup progress entries are written before serving.
        let router = build_app(
            config,
            Arc::clone(&registry),
            Arc::clone(&shutdown_ctrl),
            AppServices {
                observability,
                cluster_state: self.cluster_state,
                store_factory: self.store_factory,
                server_config: self.server_config,
                policy_store: self.policy_store,
                index_observer_factory: self.index_observer_factory,
                backfill_progress,
                // These registries are optional: callers that need disconnect
                // cleanup semantics wire them via set_lock_registry(),
                // set_topic_registry(), and set_counter_registry() before
                // calling serve(). Callers that omit the setters keep None
                // and no cleanup runs on disconnect — safe for consumers that
                // do not use locks, topics, or counters.
                lock_registry: self.lock_registry,
                topic_registry: self.topic_registry,
                counter_registry: self.counter_registry,
                query_registry: self.query_registry,
                journal_store: self.journal_store,
                search_registry: self.search_registry,
                hybrid_search_registry: self.hybrid_search_registry,
            },
        );

        // Transition to Ready so readiness probes pass.
        shutdown_ctrl.set_ready();

        // Start the connection reaper: evicts idle/half-open and never-authed
        // connections so slots and per-connection resources do not leak. Aborted
        // after the serve future returns (post-drain), so it never outlives the
        // server. Scanning a drained registry is harmless if it ticks first.
        let reaper_handle =
            super::reaper::spawn_connection_reaper(Arc::clone(&registry), reaper_config);

        let result = if let Some(ref tls_config) = tls {
            serve_tls(
                listener,
                router,
                tls_config,
                registry,
                shutdown_ctrl,
                shutdown,
            )
            .await
        } else {
            serve_plain(listener, router, registry, shutdown_ctrl, shutdown).await
        };

        reaper_handle.abort();
        result
    }
}

/// Bundle of optional services passed to `build_app`.
///
/// Grouping optional fields avoids exceeding the clippy 7-argument limit and
/// makes it clear which parameters are required vs. optional at construction.
struct AppServices {
    observability: Option<Arc<ObservabilityHandle>>,
    cluster_state: Option<Arc<ClusterState>>,
    store_factory: Option<Arc<RecordStoreFactory>>,
    server_config: Option<Arc<ArcSwap<ServerConfig>>>,
    policy_store: Option<Arc<dyn PolicyStore>>,
    index_observer_factory: Option<Arc<IndexObserverFactory>>,
    /// Pre-allocated backfill progress map. Populated by `rebuild_from_store`
    /// during startup before `set_ready()` and reused as `AppState.backfill_progress`.
    /// There must be exactly one `Arc` instance — this field carries it.
    backfill_progress: Arc<
        dashmap::DashMap<
            (String, String),
            Arc<crate::network::handlers::admin_types::BackfillProgress>,
        >,
    >,
    /// `Arc<LockRegistry>` for disconnect cleanup. `None` when the coordination
    /// service has not been wired into this router (e.g. `topgun_server` without locks).
    lock_registry: Option<Arc<crate::service::domain::LockRegistry>>,
    /// `Arc<TopicRegistry>` for disconnect cleanup.
    topic_registry: Option<Arc<crate::service::domain::messaging::TopicRegistry>>,
    /// Arc<CounterRegistry> for disconnect cleanup.
    counter_registry: Option<Arc<crate::service::domain::counter::CounterRegistry>>,
    /// `Arc<QueryRegistry>` for disconnect cleanup.
    query_registry: Option<Arc<crate::service::domain::query::QueryRegistry>>,
    /// `Arc<JournalStore>` for disconnect cleanup.
    journal_store: Option<Arc<crate::service::domain::journal::JournalStore>>,
    /// Text-search `Arc<SubscriptionRegistry>` for disconnect cleanup.
    search_registry: Option<
        Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::SearchSubscription,
            >,
        >,
    >,
    /// Hybrid-search `Arc<SubscriptionRegistry>` for disconnect cleanup.
    hybrid_search_registry: Option<
        Arc<
            crate::service::domain::search::SubscriptionRegistry<
                crate::service::domain::search::HybridSearchSubscription,
            >,
        >,
    >,
}

/// Governor rate-limit key extractor that is aware of reverse-proxy headers
/// only when the operator asserts a trusted proxy sits in front.
///
/// When `trust_forwarded_for` is `false` the key is the socket peer address
/// (`PeerIpKeyExtractor` behaviour) and any client-supplied `X-Forwarded-For` is
/// ignored — otherwise an attacker could forge that header to dodge their own
/// rate bucket or exhaust someone else's. When `true` (operator-configured
/// trusted proxy) it keys on the rightmost forwarded IP (see
/// [`trusted_forwarded_ip`]), falling back to the peer address when no
/// forwarding header is present or its rightmost entry does not parse, so each
/// real client behind the proxy is bucketed independently instead of all
/// sharing the proxy's IP.
#[derive(Debug, Clone, Copy)]
struct ProxyAwareIpKeyExtractor {
    trust_forwarded_for: bool,
}

impl KeyExtractor for ProxyAwareIpKeyExtractor {
    type Key = std::net::IpAddr;

    fn extract<T>(
        &self,
        req: &http::Request<T>,
    ) -> Result<Self::Key, tower_governor::GovernorError> {
        if self.trust_forwarded_for {
            if let Some(ip) = trusted_forwarded_ip(req.headers()) {
                return Ok(ip);
            }
        }
        // Untrusted, or trusted but no forwarding header: key on the socket peer.
        PeerIpKeyExtractor.extract(req)
    }
}

/// Single source of truth for the `topgun-server` HTTP route set.
///
/// Returns a generic `Router<AppState>` with state NOT yet applied, so any
/// caller that holds a compatible `AppState` value can call `.with_state(state)`
/// itself. This keeps route wiring in one place while allowing callers to
/// construct their own `AppState` with different field values (e.g. the binary
/// sets `operation_service` / `dispatcher`; `build_app` sets them `None`).
///
/// Both `build_app` (the `NetworkModule`-managed path) and the `topgun-server`
/// binary call this function, so a route added here is automatically served by
/// every code path — eliminating the dual-router drift that previously caused
/// routes added to `build_app` to return 404 from the real running binary.
///
/// # Parameters
/// - `rate_limit_per_ip`: sustained request rate per IP (requests/second) fed
///   to the governor rate limiter on admin and login endpoints.
/// - `rate_limit_burst`: initial burst capacity for the same governor.
/// - `mount_admin`: when `false`, the admin control plane is left off the router.
///   The admin API (`/api/admin/*`), the admin login/token/refresh routes
///   (`/api/auth/login|token|refresh`), and the `/admin` SPA are NOT mounted, so
///   they return 404 instead of exposing an unauthenticated superuser on a public
///   no-auth bind. The data plane (`/health` + probes, `/ws`, `/sync`,
///   `/metrics`, `/api/status`, `/api/auth/status`, `OpenAPI`) is always mounted.
/// - `trust_forwarded_for`: when `true`, the rate-limit key is derived from the
///   rightmost `X-Forwarded-For` entry (then `X-Real-IP`), falling back to the
///   socket peer when absent or its rightmost entry does not parse, so clients
///   behind a trusted reverse proxy are bucketed by their real IP instead of
///   all sharing the proxy's. When `false` (the default) the socket peer
///   address is used and forwarded headers are ignored — a client could
///   otherwise spoof `X-Forwarded-For` to evade or poison another IP's rate
///   bucket, so this must only be enabled when a trusted proxy that
///   appends/overwrites the header sits in front of the server.
///
/// Neither rate-limit parameter has an internal default: callers pass the values
/// they read from their own `NetworkConfig` so the production rate-limit policy is
/// always explicit and cannot silently drift.
///
/// # Panics
///
/// Panics if the governor configuration fails to build (requires non-zero
/// `rate_limit_burst`; `rate_limit_per_ip` of 0 is clamped to 1 internally).
/// In practice this cannot happen when values come from a valid `NetworkConfig`.
pub fn admin_routes(
    rate_limit_per_ip: u32,
    rate_limit_burst: u32,
    mount_admin: bool,
    trust_forwarded_for: bool,
) -> Router<AppState> {
    // Build a per-IP rate limiter for admin and login endpoints.
    // Replenishment interval derived from rate_limit_per_ip: for 100 req/s the
    // governor refills 1 token every 10 ms. burst_size controls the initial
    // burst window. /ws and /sync are excluded because those have
    // operation-level load shedding instead of HTTP-layer rate limiting.
    let mut router = Router::new()
        // Health probes -- never rate-limited (Kubernetes liveness/readiness).
        // /healthz is the ops-standard alias for /health/ready: returns 503
        // during startup recovery and 200 once the server is ready. Registered
        // once here so it surfaces on both the binary serve path and NetworkModule
        // without risking an axum duplicate-path panic.
        .route("/health", get(health_handler))
        .route("/health/live", get(liveness_handler))
        .route("/health/ready", get(readiness_handler))
        .route("/healthz", get(readiness_handler))
        // Real-time transport -- operation-level load shedding, not HTTP rate limiting
        .route("/ws", get(ws_upgrade_handler))
        .route("/sync", post(http_sync_handler))
        // Metrics and status -- internal observability endpoints
        .route("/metrics", get(metrics_handler))
        .route("/api/status", get(server_status))
        // Auth posture probe -- must be on the public router so the admin
        // frontend can call it without a token before deciding to show Login
        .route("/api/auth/status", get(auth_status));

    // The admin control plane is mounted only when `mount_admin` is set. On a
    // no-auth public bind the binary passes `false` so the unauthenticated
    // synthesized superuser cannot be reached from the network: the admin API,
    // the admin login/token/refresh routes, and the /admin SPA are simply absent
    // (404) rather than guarded by a bypassable auth check.
    if mount_admin {
        // Build a per-IP rate limiter for admin and login endpoints.
        // Replenishment interval derived from rate_limit_per_ip: for 100 req/s the
        // governor refills 1 token every 10 ms. burst_size controls the initial
        // burst window. /ws and /sync are excluded because those have
        // operation-level load shedding instead of HTTP-layer rate limiting.
        let replenish_interval_ms = (1000 / u64::from(rate_limit_per_ip).max(1)).max(1);
        let governor_config = GovernorConfigBuilder::default()
            .key_extractor(ProxyAwareIpKeyExtractor {
                trust_forwarded_for,
            })
            .per_millisecond(replenish_interval_ms)
            .burst_size(rate_limit_burst)
            .finish()
            .expect("GovernorConfig should build with non-zero burst and period");

        let governor_layer = GovernorLayer {
            config: Arc::new(governor_config),
        };

        // Static SPA serving for admin dashboard.
        //
        // The unset default stays the monorepo-relative ./admin-dashboard/dist so
        // `topgun dev` / `cargo run` from a checkout keeps working. For the prebuilt
        // npm distribution the SPA lives inside the meta package, whose path the
        // binary cannot know on its own — so the Node bin shim resolves the bundled
        // SPA from its own __dirname and injects TOPGUN_ADMIN_DIR before exec'ing
        // this binary. Layout resolution therefore lives entirely in the shim (one
        // language, cross-layout-stable); no Rust-side path probing is added.
        let admin_spa_dir = std::env::var("TOPGUN_ADMIN_DIR")
            .unwrap_or_else(|_| "./admin-dashboard/dist".to_string());
        let index_html = format!("{admin_spa_dir}/index.html");
        let serve_dir = ServeDir::new(&admin_spa_dir)
            .append_index_html_on_directories(true)
            .fallback(ServeFile::new(index_html));

        // Rate-limited routes: admin API and login are brute-force targets and
        // get per-IP throttling. All other routes (health, ws, sync, metrics,
        // docs, status, admin SPA) bypass the governor.
        let rate_limited_routes = Router::new()
            .route("/api/auth/login", post(login))
            .route("/api/auth/token", post(token_exchange_handler))
            .route("/api/auth/refresh", post(refresh_handler))
            .route("/api/admin/cluster/status", get(cluster_status))
            .route("/api/admin/maps", get(list_maps))
            .route(
                "/api/admin/settings",
                get(get_settings).put(update_settings),
            )
            .route(
                "/api/admin/policies",
                get(list_policies).post(create_policy),
            )
            .route("/api/admin/policies/{id}", delete(delete_policy))
            .route("/api/admin/tenants/{tenant}", delete(delete_tenant))
            .route("/api/admin/indexes", get(list_indexes).post(create_index))
            .route(
                "/api/admin/indexes/{map}/{attr}",
                delete(remove_index_handler),
            )
            .route(
                "/api/admin/indexes/{map}/{attr}/status",
                get(index_backfill_status),
            )
            // Vector index admin endpoints — nested under /api/admin/indexes/vector
            // to avoid collision with the existing /api/admin/indexes/{map}/{attr} routes.
            .route(
                "/api/admin/indexes/vector",
                get(list_vector_indexes).post(create_vector_index),
            )
            .route(
                "/api/admin/indexes/vector/{map}/{name}",
                delete(remove_vector_index_handler),
            )
            .route(
                "/api/admin/indexes/vector/{map}/{name}/optimize",
                post(optimize_vector_index_handler),
            )
            .route(
                "/api/admin/indexes/vector/{map}/{name}/optimize/{optimization_id}",
                delete(cancel_vector_index_optimize_handler),
            )
            .route(
                "/api/admin/indexes/vector/{map}/{name}/status",
                get(vector_index_status),
            )
            .route_layer(governor_layer);

        router = router
            // Rate-limited admin and login routes
            .merge(rate_limited_routes)
            // Static SPA for admin dashboard -- served as static files, not rate-limited
            .nest_service("/admin", serve_dir);
    }

    // The machine-readable OpenAPI JSON spec of the admin API.
    router.route("/api/openapi.json", get(|| async { openapi_json() }))
}

/// Builds the complete application router with all routes and middleware.
///
/// Takes ownership of `config` to avoid an extra clone: `build_http_layers`
/// borrows it first, then it is moved into `Arc` for the `AppState`.
#[allow(clippy::too_many_lines)]
fn build_app(
    config: NetworkConfig,
    registry: Arc<ConnectionRegistry>,
    shutdown: Arc<ShutdownController>,
    services: AppServices,
) -> Router {
    let AppServices {
        observability,
        cluster_state,
        store_factory,
        server_config,
        policy_store,
        index_observer_factory,
        backfill_progress,
        lock_registry,
        topic_registry,
        counter_registry,
        query_registry,
        journal_store,
        search_registry,
        hybrid_search_registry,
    } = services;
    let layers = build_http_layers(&config);

    // Load JWT secret from environment so the server can authenticate tokens
    // without requiring secret injection through application code paths.
    let jwt_secret = std::env::var("JWT_SECRET").ok().filter(|s| !s.is_empty());

    // Server-trusted admin-subject allow-list for the RBAC admin bypass (see
    // PolicyEvaluator). Anchors privilege to operator config, never to JWT roles.
    let admin_subjects: Arc<std::collections::HashSet<String>> = Arc::new(
        std::env::var("TOPGUN_ADMIN_SUBJECTS")
            .ok()
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    );

    // Refuse to start when auth is required but no secret is configured.
    // Only enforced when server_config is Some (production paths). Unit tests
    // and the load harness construct AppState directly with server_config: None
    // and bypass this check intentionally.
    if let Some(ref sc) = server_config {
        let cfg = sc.load();
        assert!(
            !(cfg.security.require_auth && jwt_secret.is_none()),
            "JWT_SECRET environment variable is required when require_auth is true"
        );
    }

    // Warn operators who have JWT auth enabled but no TLS configured: tokens
    // will be transmitted in plaintext over ws://.
    if jwt_secret.is_some() && config.tls.is_none() {
        warn!(
            "JWT authentication is enabled but TLS is not configured. \
             Credentials will be sent in plaintext over ws://. \
             Configure TLS for production deployments."
        );
    }

    // Extract rate limit config before config is moved into Arc<AppState>.
    let rate_limit_per_ip = config.rate_limit_per_ip;
    let rate_limit_burst = config.rate_limit_burst;
    let trust_forwarded_for = config.trust_forwarded_for;

    // Build a single shared HTTP client for all JWKS/OIDC providers so that
    // connection pooling is shared rather than fragmented across providers.
    let http_client = reqwest::Client::new();

    // Construct provider instances from config. HmacProvider needs no HTTP
    // client; JwksProvider and OidcProvider share the client.
    let auth_providers: Vec<Arc<dyn AuthProvider>> = config
        .auth_providers
        .iter()
        .map(|cfg| -> Arc<dyn AuthProvider> {
            match cfg {
                AuthProviderConfig::Jwks {
                    name,
                    jwks_url,
                    issuer,
                    audience,
                    claims,
                } => Arc::new(JwksProvider::new(
                    name.clone(),
                    jwks_url.clone(),
                    issuer.clone(),
                    audience.clone(),
                    claims.clone(),
                    http_client.clone(),
                )),
                AuthProviderConfig::Oidc {
                    name,
                    issuer_url,
                    audience,
                    claims,
                } => Arc::new(OidcProvider::new(
                    name.clone(),
                    issuer_url.clone(),
                    audience.clone(),
                    claims.clone(),
                    http_client.clone(),
                )),
                AuthProviderConfig::Hmac {
                    name,
                    secret,
                    issuer,
                    claims,
                } => Arc::new(HmacProvider::new(
                    name.clone(),
                    secret.clone(),
                    issuer.clone(),
                    claims.clone(),
                )),
            }
        })
        .collect();

    // Durable per-device confirmed-apply frontier over the shared data store (the
    // same redb backend as the record store). None when no store is wired.
    let frontier = store_factory.as_ref().map(|f| {
        Arc::new(crate::tombstone_frontier_impl::TombstoneFrontier::new(
            Some(f.data_store()),
        ))
    });

    let op_budgets = AppState::op_budgets_for(&config);
    let state = AppState {
        registry,
        shutdown,
        config: Arc::new(config),
        start_time: Instant::now(),
        observability,
        operation_service: None,
        dispatcher: None,
        jwt_secret,
        cluster_state,
        store_factory,
        frontier,
        server_config,
        policy_store,
        admin_subjects,
        auth_providers: Arc::new(auth_providers),
        refresh_grant_store: None,
        auth_validator: None,
        index_observer_factory,
        // Use the pre-allocated Arc from serve() — same instance that was passed
        // to rebuild_from_store, so startup progress entries are already visible.
        backfill_progress,
        lock_registry,
        topic_registry,
        counter_registry,
        query_registry,
        journal_store,
        search_registry,
        hybrid_search_registry,
        // This NetworkModule-managed path always mounts the admin plane and
        // enforces auth, so the extractor guard is enabled to match.
        admin_enabled: true,
        // Resolve the vector-index sidecar path from env once here, at the
        // construction boundary, so request handlers stay env-free.
        vector_index_path: Some(crate::network::handlers::admin::vector_index_path_from_env()),
        op_budgets,
    };

    // Delegate all route wiring to admin_routes() — the single source of truth
    // for the route set both build_app and the binary serve. This ensures the
    // production server and the binary can never drift apart.
    //
    // This NetworkModule-managed path cannot compute bind posture from a startup
    // decision (the listener is bound elsewhere), so it always mounts the admin
    // plane; auth is enforced on this path, so the admin routes are JWT-protected.
    // The binary serve path computes posture and passes the gated flag itself.
    admin_routes(
        rate_limit_per_ip,
        rate_limit_burst,
        true,
        trust_forwarded_for,
    )
    .layer(layers)
    .with_state(state)
}

/// Serves plain HTTP/WS connections using axum's built-in server.
///
/// Uses `into_make_service_with_connect_info` so that the peer `SocketAddr` is
/// injected into each request's extensions. This is required by
/// `PeerIpKeyExtractor` to identify which IP to rate-limit.
async fn serve_plain(
    listener: TcpListener,
    router: Router,
    registry: Arc<ConnectionRegistry>,
    shutdown_ctrl: Arc<ShutdownController>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    info!("Serving plain HTTP/WS connections");

    // Keep a small message from waiting in the kernel, for an earlier one's
    // acknowledgement or behind a long answer the writer passed (TG-WS-004).
    axum::serve(
        axum::serve::ListenerExt::tap_io(
            listener,
            crate::network::handlers::websocket::tune_client_socket,
        ),
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;

    drain_connections(registry, shutdown_ctrl).await;
    Ok(())
}

/// Tunes the socket of a TLS connection, as `tap_io` tunes a plain one.
/// axum-server's own `NoDelayAcceptor` would drop a connection whose socket
/// refuses the option.
#[derive(Clone, Copy)]
struct TuningAcceptor;

impl<S> axum_server::accept::Accept<TcpStream, S> for TuningAcceptor {
    type Stream = TcpStream;
    type Service = S;
    type Future = std::future::Ready<std::io::Result<(TcpStream, S)>>;

    fn accept(&self, mut stream: TcpStream, service: S) -> Self::Future {
        crate::network::handlers::websocket::tune_client_socket(&mut stream);
        std::future::ready(Ok((stream, service)))
    }
}

/// Serves TLS connections using `axum-server` with rustls.
///
/// Reuses the pre-bound TCP listener by converting it to a `std::net::TcpListener`.
async fn serve_tls(
    listener: TcpListener,
    router: Router,
    tls_config: &super::config::TlsConfig,
    registry: Arc<ConnectionRegistry>,
    shutdown_ctrl: Arc<ShutdownController>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};

    // Both rustls crypto providers are compiled into this crate (axum-server's
    // `tls-rustls` enables aws-lc-rs, reqwest's `rustls-tls` enables ring), so
    // rustls cannot pick one by itself and building the server configuration
    // panics unless a process default is installed. Installing is idempotent:
    // a provider already installed wins and this call is a no-op.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let rustls_config = RustlsConfig::from_pem_file(&tls_config.cert_path, &tls_config.key_path)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to load TLS certificates: {e}"))?;

    let addr = listener.local_addr()?;
    let std_listener = listener.into_std()?;
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();

    // Spawn a task that waits for the shutdown signal and triggers graceful
    // shutdown on the axum-server handle.
    tokio::spawn(async move {
        shutdown.await;
        shutdown_handle.graceful_shutdown(None);
    });

    info!("Serving TLS connections on {}", addr);

    let acceptor = RustlsAcceptor::new(rustls_config).acceptor(TuningAcceptor);
    axum_server::from_tcp(std_listener)
        .acceptor(acceptor)
        .handle(handle)
        // With connect info, as plain serving does, so handlers that key by
        // the client address see the peer (`TG-RATE-002`).
        .serve(router.into_make_service_with_connect_info::<SocketAddr>())
        .await?;

    drain_connections(registry, shutdown_ctrl).await;
    Ok(())
}

/// Drains all connections and transitions to Stopped state.
///
/// Sends a Close frame to every active connection, then waits for
/// in-flight requests to complete (up to 30 seconds).
async fn drain_connections(
    registry: Arc<ConnectionRegistry>,
    shutdown_ctrl: Arc<ShutdownController>,
) {
    shutdown_ctrl.trigger_shutdown();

    let handles = registry.drain_all();
    let count = handles.len();
    if count > 0 {
        info!("Draining {} connections", count);
        for handle in &handles {
            let _ = handle.try_send(OutboundMessage::Close(Some(
                "server shutting down".to_string(),
            )));
        }
    }

    let drained = shutdown_ctrl.wait_for_drain(Duration::from_secs(30)).await;
    if drained {
        info!("All connections drained successfully");
    } else {
        warn!("Drain timeout expired with in-flight requests remaining");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::HealthState;

    // ── Proxy-aware rate-limit key extractor (audit F8 / TODO-513) ────

    /// Builds a request carrying a `ConnectInfo` peer address and an optional
    /// `X-Forwarded-For` header, mirroring what the governor layer sees.
    fn request_with(peer: std::net::IpAddr, xff: Option<&str>) -> http::Request<()> {
        let mut req = http::Request::new(());
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                peer, 5000,
            )));
        if let Some(value) = xff {
            req.headers_mut()
                .insert("x-forwarded-for", value.parse().unwrap());
        }
        req
    }

    /// Untrusted (default): a spoofable `X-Forwarded-For` is ignored and the key
    /// is the socket peer address. This is the security-critical negative
    /// control — without it, any client could forge XFF to dodge or poison
    /// another IP's rate bucket.
    #[test]
    fn proxy_aware_extractor_ignores_forwarded_header_when_untrusted() {
        let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
        let req = request_with(peer, Some("203.0.113.7"));
        let key = ProxyAwareIpKeyExtractor {
            trust_forwarded_for: false,
        }
        .extract(&req)
        .expect("peer addr is present");
        assert_eq!(
            key, peer,
            "untrusted mode must key on the socket peer, not XFF"
        );
    }

    /// Trusted proxy configured: distinct `X-Forwarded-For` values key into
    /// distinct buckets, so clients behind the proxy are throttled
    /// independently instead of all sharing the proxy's single IP.
    #[test]
    fn proxy_aware_extractor_uses_forwarded_header_when_trusted() {
        let proxy = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
        let extractor = ProxyAwareIpKeyExtractor {
            trust_forwarded_for: true,
        };

        let client_a = extractor
            .extract(&request_with(proxy, Some("203.0.113.7")))
            .expect("XFF present");
        let client_b = extractor
            .extract(&request_with(proxy, Some("198.51.100.9")))
            .expect("XFF present");

        assert_eq!(
            client_a,
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7))
        );
        assert_eq!(
            client_b,
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 9))
        );
        assert_ne!(
            client_a, client_b,
            "two clients behind the same proxy must land in separate buckets"
        );
    }

    /// Trusted mode still falls back to the peer address when no forwarding
    /// header is present (direct connection to a proxy-configured server).
    #[test]
    fn proxy_aware_extractor_trusted_falls_back_to_peer_without_header() {
        let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
        let key = ProxyAwareIpKeyExtractor {
            trust_forwarded_for: true,
        }
        .extract(&request_with(peer, None))
        .expect("peer addr is present");
        assert_eq!(key, peer);
    }

    /// Security-critical: with an appending proxy (`$proxy_add_x_forwarded_for`),
    /// the header is `<client-forgeable…>, <real peer>`. The extractor must key
    /// on the **rightmost** entry (appended by the trusted proxy), not the
    /// leftmost (attacker-controlled). Two attackers forging different leftmost
    /// values but routed through the same proxy hop must collapse into the SAME
    /// bucket — otherwise rate limiting is trivially evaded by rotating the
    /// forged value, and another IP's bucket can be poisoned.
    #[test]
    fn proxy_aware_extractor_keys_on_rightmost_forwarded_entry() {
        let proxy = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
        let extractor = ProxyAwareIpKeyExtractor {
            trust_forwarded_for: true,
        };
        let real_client = std::net::IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 9));

        // Attacker forges a different leftmost value on each request; the proxy
        // appends the same real peer IP on the right.
        let key1 = extractor
            .extract(&request_with(proxy, Some("203.0.113.7, 198.51.100.9")))
            .expect("XFF present");
        let key2 = extractor
            .extract(&request_with(proxy, Some("8.8.8.8, 198.51.100.9")))
            .expect("XFF present");

        assert_eq!(key1, real_client, "must key on the rightmost (proxy) entry");
        assert_eq!(key2, real_client, "must key on the rightmost (proxy) entry");
        assert_eq!(
            key1, key2,
            "rotating the forged leftmost value must not create fresh buckets"
        );

        // Poisoning attempt: attacker tries to bill a victim by forging the
        // victim's IP on the left — still ignored in favour of the proxy entry.
        let victim_forge = extractor
            .extract(&request_with(proxy, Some("192.0.2.123, 198.51.100.9")))
            .expect("XFF present");
        assert_eq!(
            victim_forge, real_client,
            "a forged leftmost victim IP must not move the request into the victim's bucket"
        );
    }

    /// The table `NetworkModule` serves is built from the configuration it was
    /// given: a budget of 3 refuses the second `OP_BATCH(3)`, which the default
    /// budget of 40 000 would admit.
    #[tokio::test]
    async fn the_module_table_uses_the_configured_rate() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        use topgun_core::messages::{ClientOp, Message, OpBatchMessage, OpBatchPayload};

        let mut config = NetworkConfig {
            host: "127.0.0.1".to_string(),
            ..NetworkConfig::default()
        };
        config.connection.data_plane_max_ops_per_sec = 1;
        config.connection.data_plane_ops_burst = 3;
        let mut module = NetworkModule::new(config);
        let port = module.start().await.expect("start should succeed");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            module
                .serve(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("serve should not fail");
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .expect("WS connect should succeed");
        let batch = rmp_serde::to_vec_named(&Message::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![ClientOp::default(); 3],
                write_concern: None,
                timeout: None,
            },
        }))
        .expect("serializes");
        for _ in 0..2 {
            ws.send(WsMessage::Binary(batch.clone().into()))
                .await
                .expect("frame is sent");
        }
        let refused = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(Ok(frame)) = ws.next().await {
                if let WsMessage::Binary(bytes) = frame {
                    if let Ok(Message::Error { payload }) = rmp_serde::from_slice::<Message>(&bytes)
                    {
                        if payload.code == 429 {
                            return true;
                        }
                    }
                }
            }
            false
        })
        .await;
        assert_eq!(
            refused,
            Ok(true),
            "the configured burst of 3 refuses the second batch"
        );
        drop(shutdown_tx);
    }

    // ── Test helper ───────────────────────────────────────────────────

    /// Starts a server on an OS-assigned port and returns the port,
    /// shared registry, shared shutdown controller, a oneshot sender
    /// that triggers graceful shutdown when sent or dropped, and a
    /// `JoinHandle` for the serve task so callers can verify completion.
    async fn start_server() -> (
        u16,
        Arc<ConnectionRegistry>,
        Arc<ShutdownController>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut module = NetworkModule::new(NetworkConfig::default());
        let registry = module.registry();
        let shutdown_ctrl = module.shutdown_controller();
        let port = module.start().await.expect("start should succeed");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let serve_handle = tokio::spawn(async move {
            module
                .serve(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("serve should not fail");
        });

        // Give the server a moment to transition to Ready.
        tokio::time::sleep(Duration::from_millis(50)).await;

        (port, registry, shutdown_ctrl, shutdown_tx, serve_handle)
    }

    // ── Unit tests ────────────────────────────────────────────────────

    /// A self-signed certificate for `localhost` / `127.0.0.1` and its key, for
    /// the TLS serve path. The client accepts any certificate, so its dates and
    /// names never matter.
    const TEST_CERT_PEM: &str = r"-----BEGIN CERTIFICATE-----
MIIBejCCASCgAwIBAgIUc5xSjHWpqTFu2kLrsViAN/tIF7UwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTEyODE2NDAyOVoYDzIxMjYxMTA0
MTY0MDI5WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAAS4fTH60GidK6dAb+RsGqEu0FEfp8bCZKQYXFArbTBp3A/0f8Ddv2BN
jvxNX1zwaQDTbpS7rPjozEfjXK2IDR7Zo04wTDAdBgNVHQ4EFgQU2qoKhE5MYiKx
pQSf4j62yvqEtXQwDwYDVR0TAQH/BAUwAwEB/zAaBgNVHREEEzARgglsb2NhbGhv
c3SHBH8AAAEwCgYIKoZIzj0EAwIDSAAwRQIgEvr8/Lt7An8yQsoyajj3HyweqThe
CMUwyOP4TDbU72ICIQCDmIxDdbU93mriaKXRBUqdn8gDEvtL3RJXGmJkhlO/jQ==
-----END CERTIFICATE-----
";
    const TEST_KEY_PEM: &str = r"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgplVH+k2N0q5TKIPv
APtu2n4ahnTBkJRSj8RGvPWknEmhRANCAAS4fTH60GidK6dAb+RsGqEu0FEfp8bC
ZKQYXFArbTBp3A/0f8Ddv2BNjvxNX1zwaQDTbpS7rPjozEfjXK2IDR7Z
-----END PRIVATE KEY-----
";

    #[tokio::test]
    async fn the_tls_acceptor_tunes_the_socket() {
        use axum_server::accept::Accept;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let _client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let (server, ()) = TuningAcceptor.accept(server, ()).await.expect("accepted");
        assert!(server.nodelay().expect("read the option"));
    }

    #[tokio::test]
    async fn serve_tls_passes_the_peer_address() {
        use axum::extract::ConnectInfo;

        let dir = tempfile::tempdir().expect("tempdir");
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, TEST_CERT_PEM).expect("write cert");
        std::fs::write(&key_path, TEST_KEY_PEM).expect("write key");
        let tls = super::super::config::TlsConfig {
            cert_path,
            key_path,
            ca_cert_path: None,
        };

        let router = Router::new().route(
            "/peer",
            get(|request: axum::extract::Request| async move {
                request
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .map_or_else(|| "absent".to_string(), |info| info.0.ip().to_string())
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            serve_tls(
                listener,
                router,
                &tls,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(ShutdownController::new()),
                async move {
                    let _ = stop_rx.await;
                },
            )
            .await
        });

        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client");
        let mut answer = None;
        for _ in 0..50 {
            match client
                .get(format!("https://127.0.0.1:{port}/peer"))
                .send()
                .await
            {
                Ok(response) => {
                    answer = Some(response.text().await.expect("body"));
                    break;
                }
                Err(_) if !server.is_finished() => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("serve_tls ended: {e}; {:?}", server.await),
            }
        }
        assert_eq!(answer.as_deref(), Some("127.0.0.1"));
        let _ = stop_tx.send(());
    }

    #[test]
    fn set_registry_setters_store_provided_arcs() {
        use crate::service::domain::counter::CounterRegistry;
        use crate::service::domain::messaging::TopicRegistry;
        use crate::service::domain::LockRegistry;

        let mut module = NetworkModule::new(NetworkConfig::default());

        let lock = Arc::new(LockRegistry::new());
        let topic = Arc::new(TopicRegistry::new());
        let counter = Arc::new(CounterRegistry::new("test-node".to_string()));

        let lock_clone = Arc::clone(&lock);
        let topic_clone = Arc::clone(&topic);
        let counter_clone = Arc::clone(&counter);

        module.set_lock_registry(lock);
        module.set_topic_registry(topic);
        module.set_counter_registry(counter);

        assert!(
            Arc::ptr_eq(module.lock_registry.as_ref().unwrap(), &lock_clone),
            "set_lock_registry must store the provided Arc"
        );
        assert!(
            Arc::ptr_eq(module.topic_registry.as_ref().unwrap(), &topic_clone),
            "set_topic_registry must store the provided Arc"
        );
        assert!(
            Arc::ptr_eq(module.counter_registry.as_ref().unwrap(), &counter_clone),
            "set_counter_registry must store the provided Arc"
        );
    }

    #[test]
    fn new_creates_module_without_binding() {
        let module = NetworkModule::new(NetworkConfig::default());
        assert!(module.listener.is_none());
    }

    #[test]
    fn registry_returns_shared_arc() {
        let module = NetworkModule::new(NetworkConfig::default());
        let r1 = module.registry();
        let r2 = module.registry();
        assert!(Arc::ptr_eq(&r1, &r2));
    }

    #[test]
    fn shutdown_controller_returns_shared_arc() {
        let module = NetworkModule::new(NetworkConfig::default());
        let s1 = module.shutdown_controller();
        let s2 = module.shutdown_controller();
        assert!(Arc::ptr_eq(&s1, &s2));
    }

    #[test]
    fn build_router_creates_router() {
        let module = NetworkModule::new(NetworkConfig::default());
        let _router = module.build_router();
    }

    #[tokio::test]
    async fn start_binds_to_os_assigned_port() {
        let mut module = NetworkModule::new(NetworkConfig::default());
        let port = module.start().await.expect("start should succeed");
        assert!(port > 0, "OS-assigned port should be > 0");
        assert!(module.listener.is_some());
    }

    #[tokio::test]
    #[should_panic(expected = "start() must be called before serve()")]
    async fn serve_panics_without_start() {
        let module = NetworkModule::new(NetworkConfig::default());
        let _ = module.serve(std::future::pending::<()>()).await;
    }

    // ── Integration tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn health_endpoint_responds_with_ready() {
        let (port, _registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        let resp = reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await
            .expect("health request should succeed");

        assert_eq!(resp.status(), 200);

        let body: serde_json::Value = resp.json().await.expect("body should be JSON");
        assert_eq!(body["state"], "ready");

        drop(shutdown_tx);
    }

    #[tokio::test]
    async fn liveness_and_readiness_endpoints() {
        let (port, _registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        let live_resp = reqwest::get(format!("http://127.0.0.1:{port}/health/live"))
            .await
            .expect("liveness request should succeed");
        assert_eq!(live_resp.status(), 200);

        let ready_resp = reqwest::get(format!("http://127.0.0.1:{port}/health/ready"))
            .await
            .expect("readiness request should succeed");
        assert_eq!(ready_resp.status(), 200);

        drop(shutdown_tx);
    }

    // Serialize against other tests in this module to reduce CPU/scheduler
    // contention on the WebSocket close-detection path. The disconnect poll
    // below uses a generous hang-detection timeout rather than a tight
    // latency budget, so it stays green even when scheduling is contended.
    #[tokio::test]
    #[serial_test::serial]
    async fn websocket_upgrade_and_registry_tracking() {
        let (port, registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        assert_eq!(registry.count(), 0, "no connections initially");

        let (ws_stream, _response) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
                .await
                .expect("WS connect should succeed");

        // Wait for the server to register the connection.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(registry.count(), 1, "one WS connection registered");

        // Drop the WS stream to trigger disconnect.
        drop(ws_stream);

        // Poll until the server deregisters the connection. The ceiling is a
        // generous hang detector (mirrors the server's own 30s connection-drain
        // budget), not a latency assertion: the loop exits the instant
        // deregistration is observed, so a healthy run finishes in well under a
        // second and the timeout only trips if deregistration never happens.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if registry.count() == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "registry.count() did not reach 0 within 30s, current: {}",
                registry.count()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        drop(shutdown_tx);
    }

    #[tokio::test]
    async fn post_sync_returns_msgpack() {
        let (port, _registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        let client = reqwest::Client::new();
        // Empty body is treated as an empty HttpSyncRequest; handler returns 200
        // with a MsgPack-encoded HttpSyncResponse.
        let resp = client
            .post(format!("http://127.0.0.1:{port}/sync"))
            .body(vec![])
            .send()
            .await
            .expect("POST /sync should succeed");

        assert_eq!(resp.status(), 200);

        let content_type = resp
            .headers()
            .get("content-type")
            .expect("content-type header should be present")
            .to_str()
            .expect("content-type should be valid UTF-8");
        assert_eq!(content_type, "application/msgpack");

        let body = resp.bytes().await.expect("body read should succeed");
        let decoded: topgun_core::messages::HttpSyncResponse = rmp_serde::from_slice(&body)
            .expect("response body should be valid MsgPack HttpSyncResponse");
        // server_hlc.millis must be populated with a positive wall-clock value.
        assert!(decoded.server_hlc.millis > 0);

        drop(shutdown_tx);
    }

    #[tokio::test]
    async fn post_sync_malformed_body_returns_400() {
        let (port, _registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://127.0.0.1:{port}/sync"))
            .body(vec![0xFF_u8, 0xFF_u8])
            .send()
            .await
            .expect("POST /sync request should complete");

        assert_eq!(resp.status(), 400);

        drop(shutdown_tx);
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_and_stops() {
        let (port, _registry, shutdown_ctrl, shutdown_tx, serve_handle) = start_server().await;

        assert_eq!(shutdown_ctrl.health_state(), HealthState::Ready);

        // Verify the server is accepting requests.
        let resp = reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await
            .expect("health request should succeed before shutdown");
        assert_eq!(resp.status(), 200);

        // Trigger shutdown.
        drop(shutdown_tx);

        // Verify that the serve task completes within a reasonable timeout.
        tokio::time::timeout(Duration::from_secs(5), serve_handle)
            .await
            .expect("serve task should complete within 5s")
            .expect("serve task should not panic");

        // After serve completes, health state should be Draining or Stopped.
        let state = shutdown_ctrl.health_state();
        assert!(
            state == HealthState::Draining || state == HealthState::Stopped,
            "expected Draining or Stopped after serve completes, got {state:?}"
        );
    }

    #[tokio::test]
    async fn request_id_header_is_present_in_response() {
        let (port, _registry, _shutdown_ctrl, shutdown_tx, _handle) = start_server().await;

        let resp = reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await
            .expect("health request should succeed");

        let request_id = resp
            .headers()
            .get("x-request-id")
            .expect("X-Request-Id header should be present in response");

        // UUID v4 format: 8-4-4-4-12 hex characters
        let id_str = request_id
            .to_str()
            .expect("X-Request-Id should be valid UTF-8");
        assert!(!id_str.is_empty(), "X-Request-Id should not be empty");
        assert_eq!(
            id_str.len(),
            36,
            "X-Request-Id should be a UUID (36 chars): {id_str}"
        );

        drop(shutdown_tx);
    }

    /// Starts a server with a custom `NetworkConfig` and returns the same
    /// tuple as `start_server`.
    async fn start_server_with_config(
        config: NetworkConfig,
    ) -> (
        u16,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut module = NetworkModule::new(config);
        let port = module.start().await.expect("start should succeed");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let serve_handle = tokio::spawn(async move {
            module
                .serve(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("serve should not fail");
        });

        tokio::time::sleep(Duration::from_millis(50)).await;

        (port, shutdown_tx, serve_handle)
    }

    /// Verifies that sending more requests than `rate_limit_burst` to a
    /// rate-limited endpoint returns HTTP 429 with a `Retry-After` header.
    /// Endpoints like /health and /sync must never be affected.
    #[tokio::test]
    async fn rate_limit_triggers_429_on_admin_endpoint_after_burst() {
        let config = NetworkConfig {
            // A burst of 2 means the 3rd and subsequent requests are throttled.
            rate_limit_burst: 2,
            ..NetworkConfig::default()
        };
        let (port, shutdown_tx, _handle) = start_server_with_config(config).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/api/admin/cluster/status");

        let mut last_status = reqwest::StatusCode::OK;
        // Send burst+2 requests; at least one must return 429 once the burst is exhausted.
        for _ in 0..(2 + 2) {
            let resp = client
                .get(&url)
                .send()
                .await
                .expect("request should complete");
            last_status = resp.status();
            if last_status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                // Confirm Retry-After header is present on 429 responses.
                assert!(
                    resp.headers().contains_key("retry-after"),
                    "429 response must include Retry-After header"
                );
                break;
            }
        }

        assert_eq!(
            last_status,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "Expected 429 after exhausting burst of 2; last status was {last_status}"
        );

        drop(shutdown_tx);
    }

    /// Verifies that /health is never affected by rate limiting even when
    /// the burst limit is set to a very low value.
    #[tokio::test]
    async fn rate_limit_does_not_apply_to_health_endpoint() {
        let config = NetworkConfig {
            rate_limit_burst: 1,
            ..NetworkConfig::default()
        };
        let (port, shutdown_tx, _handle) = start_server_with_config(config).await;

        let client = reqwest::Client::new();

        // Send many requests to /health; none should be rate-limited.
        for _ in 0..5 {
            let resp = client
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .expect("health request should succeed");
            assert_eq!(
                resp.status(),
                200,
                "/health must never return 429 regardless of rate limit config"
            );
        }

        drop(shutdown_tx);
    }
}

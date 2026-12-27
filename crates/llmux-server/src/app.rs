use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::{DefaultBodyLimit, OriginalUri},
    http::{Method, StatusCode, Uri},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Extension, Router,
};
use std::task::{Context, Poll};
use tower::{Layer, Service};
use llmux_core::aggregate::{AggregateResolution, AggregateRouter};
use llmux_core::dispatcher::{DispatchRouter, ModelResolution};
use serde_json::Value;
use sqlx::SqlitePool;
use crate::middleware::AuthContext;

pub const HOT_CACHE_TTL: Duration = Duration::from_secs(60);
// ponytail: simple TTL caches for hot-path SQL — avoid 2 RTT per request (auth + alias)
tokio::task_local! {
    pub static CLIENT_IP: String;
    /// 当前请求的网关密钥 id，统计按密钥筛选靠它落到 usage_logs。
    /// 与 CLIENT_IP 不同：它**不能**在 RequestLogMiddleware 里 scope ——
    /// 那层跑在鉴权中间件之外，AuthContext 那时还不存在。由 v1_auth_middleware
    /// 在校验通过后 scope。
    pub static API_KEY_ID: Option<i64>;
}

#[derive(Debug, Clone)]
pub struct CachedAuth {
    pub ctx: AuthContext,
    pub expires: Instant,
}
#[derive(Debug, Clone)]
pub struct CachedModel {
    pub resolution: ModelResolution,
    pub expires: Instant,
}
#[derive(Debug, Clone)]
pub struct CachedAggregate {
    pub resolution: Option<AggregateResolution>,
    pub expires: Instant,
}
use tower_http::{
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};

use crate::routes::{accounts, auth, dashboard, health, keys, model_prices, models, settings, stats, system, usage, v1};

static TIME_FMT: LazyLock<Vec<time::format_description::BorrowedFormatItem<'static>>> =
    LazyLock::new(|| time::format_description::parse_borrowed::<1>("[hour]:[minute]:[second]").unwrap());
use crate::routes::models::TestQueueState;

#[derive(Clone)]
pub struct ModelsCache {
    pub data: Vec<Value>,
    pub created_at: i64,
    pub refreshing: bool,
}

#[derive(Debug, Clone)]
pub enum TuiEvent {
    Request {
        timestamp: String,
        method: String,
        path: String,
        status: u16,
        latency_ms: i64,
        model: String,
    },
    Dispatch {
        timestamp: String,
        account: String,
        model: String,
        url: String,
        tag: Option<String>,
    },
    Retry {
        account: String,
        status: u16,
        message: String,
    },
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub master_key: String,
    pub data_dir: std::path::PathBuf,
    pub base_path: String,
    pub test_queue: Arc<Mutex<TestQueueState>>,
    pub dispatch_router: Arc<Mutex<DispatchRouter>>, // ponytail: std Mutex — critical section is µs, no need for async lock
    pub aggregate_router: Arc<Mutex<AggregateRouter>>,
    pub models_cache: Arc<Mutex<Option<ModelsCache>>>,
    pub tui_tx: Option<tokio::sync::mpsc::UnboundedSender<TuiEvent>>,
    pub auth_cache: Arc<Mutex<HashMap<String, CachedAuth>>>,
    pub model_cache: Arc<Mutex<HashMap<String, CachedModel>>>,
    pub aggregate_cache: Arc<Mutex<HashMap<String, CachedAggregate>>>,
    pub sessions: Arc<Mutex<HashMap<String, Instant>>>,
    /// 进行中的 Codex 设备码登录（界面点「Codex 登录」发起）。只活 15 分钟，
    /// 所以刻意不落盘 —— 重启等于重新发起登录，本来就得重来。
    pub codex_device_logins:
        Arc<Mutex<HashMap<String, crate::routes::system::DeviceLoginSession>>>,
    /// Google AI Pro（授权码 + PKCE）登录会话，只存内存、15 分钟有效。
    /// verifier/授权码绝不写进这里以外的任何地方，重启即失效。
    pub gemini_logins: Arc<Mutex<HashMap<String, crate::routes::system::GeminiLoginSession>>>,
    /// Providers whose upstream rejected the `prompt_cache_breakpoint` marker.
    /// Requests routed to them are converted without it.
    pub cache_breakpoint_unsupported: Arc<Mutex<HashSet<String>>>,
    /// 上游 usage 不可信的账户（`usage_estimate_accounts` 设置，逗号分隔的 id）。
    /// 命中时下发客户端的 usage 改用本地估算，见
    /// [`llmux_core::usage_estimate`] 与 [`AppState::usage_estimate_enabled`]。
    pub usage_estimate_accounts: Arc<Mutex<HashSet<i64>>>,
    /// Shared cap for all actual account balance upstream requests.
    pub usage_writer: crate::routes::v1::helpers::UsageWriter,
    pub balance_probe_slots: Arc<tokio::sync::Semaphore>,
}

pub type AppRouter = Router;

/// Layer that logs every request with method + path + key headers
#[derive(Clone)]
struct RequestLogLayer {
    tui_tx: Option<tokio::sync::mpsc::UnboundedSender<TuiEvent>>,
    base_path: String,
}

impl<S> Layer<S> for RequestLogLayer {
    type Service = RequestLogMiddleware<S>;
    fn layer(&self, inner: S) -> Self::Service {
        RequestLogMiddleware {
            inner,
            tui_tx: self.tui_tx.clone(),
            base_path: self.base_path.clone(),
        }
    }
}

#[derive(Clone)]
struct RequestLogMiddleware<S> {
    inner: S,
    tui_tx: Option<tokio::sync::mpsc::UnboundedSender<TuiEvent>>,
    base_path: String,
}

impl<S, B> Service<http::Request<B>> for RequestLogMiddleware<S>
where
    S: Service<http::Request<B>, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let method = req.method().clone();
        let uri = req.uri().clone();
        let path = uri.path().to_string();
        let base_path = self.base_path.clone();
        let tui_tx = self.tui_tx.clone();
        let start = std::time::Instant::now();

        // Skip logging for dev static files
        let is_static = path.ends_with(".svg") || path.ends_with(".ico") || path.ends_with(".png");

        // Capture the client IP (nginx sits in front — trust XFF/X-Real-IP).
        let client_ip = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next().map(str::trim).map(String::from))
            .or_else(|| {
                req.headers()
                    .get("x-real-ip")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from)
            })
            .unwrap_or_default();

        let fut = self.inner.call(req);
        Box::pin(async move {
            let res = CLIENT_IP.scope(client_ip, fut).await?;
            let status = res.status();
            let code = status.as_u16();
            let latency_ms = start.elapsed().as_millis() as i64;

            if !is_static {
                let effective = if !base_path.is_empty() && path.starts_with(base_path.as_str()) {
                    let s = &path[base_path.len()..];
                    if s.is_empty() { "/" } else { s }
                } else { path.as_str() };
                let kind_icon = if effective.starts_with("/v1/chat/completions") || effective.starts_with("/v1/messages") {
                    "💬"
                } else if effective.starts_with("/v1") {
                    "🚀"
                } else if effective.starts_with("/api/models") || effective.starts_with("/api/health") || effective.starts_with("/api/activity") {
                    "🤖"
                } else if effective.starts_with("/api/accounts") || effective.starts_with("/api/auth") {
                    "👤"
                } else if effective.starts_with("/api/keys") {
                    "🔑"
                } else if effective.starts_with("/api/settings") || effective.starts_with("/api/export") || effective.starts_with("/api/import") {
                    "⚙️"
                } else if effective.starts_with("/api/system") {
                    "🖥️"
                } else {
                    "🌐"
                };
                let status_icon = if code < 300 {
                    "✅"
                } else if code < 500 {
                    "⚠️"
                } else {
                    "❌"
                };
                tracing::info!(
                    "{status_icon} {code} → {kind_icon} {method} {path}",
                );
                // AI routes: Request events are sent from route handlers (with model name).
                // Non-AI routes: send here without model.
                let is_ai = effective.starts_with("/v1/");
                if !is_ai {
                    if let Some(tx) = &tui_tx {
                        let ts = time::OffsetDateTime::now_utc()
                            .format(&TIME_FMT)
                            .unwrap_or_default();
                        let _ = tx.send(TuiEvent::Request {
                            timestamp: ts,
                            method: method.to_string(),
                            path: path.clone(),
                            status: code,
                            latency_ms,
                            model: String::new(),
                        });
                    }
                }
            }
            Ok(res)
        })
    }
}

/// 把任何带 `/v1/v1/` 的请求路径归一化为单 `/v1/`,在 axum 路由匹配之前执行。
/// 部署在 serve() 的最外层(整个 Router 之外),对所有接口生效,无需逐路由适配。
#[derive(Clone, Default)]
struct V1NormalizeLayer;

impl<S> Layer<S> for V1NormalizeLayer {
    type Service = V1Normalize<S>;    fn layer(&self, inner: S) -> Self::Service {
        V1Normalize { inner }
    }
}

#[derive(Clone)]
pub struct V1Normalize<S> {
    inner: S,
}

impl<S, B> Service<http::Request<B>> for V1Normalize<S>
where
    S: Service<http::Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        // ponytail: 只做一次字符串替换,不区分场景 — 兼容层语义就是"宽松归一化"
        if req.uri().path().contains("/v1/v1/") {
            let (mut parts, body) = req.into_parts();
            parts.uri = normalize_gateway_uri(&parts.uri)
                .to_string()
                .parse()
                .unwrap_or_else(|_| parts.uri.clone());
            return self.inner.call(http::Request::from_parts(parts, body));
        }
        self.inner.call(req)
    }
}

/// Claude Desktop / Claude Code 的 gateway discovery 会把 `/v1/models` 拼在它自己的
/// base URL 后面,并且客户端硬过滤掉 id 不匹配 `/(claude|anthropic)/i` 的条目。
/// 所以给它单开一个挂载点:把 Desktop 的 Gateway base URL 设成 `{base}/cc`,只有
/// 走这个前缀的 `/v1/models` 才广告 `claude-<alias>`,其余入口一律裸别名。
/// 收到的 `claude-<alias>` 由 `llmux_core::dispatcher::find_alias` 还原回真实别名。
pub const DESKTOP_SEGMENT: &str = "cc";

fn desktop_router() -> AppRouter {
    Router::new()
        .route("/v1/chat/completions", post(v1::chat_completions))
        .route("/v1/responses", post(v1::responses))
        .route("/v1/messages", post(v1::messages))
        .route("/v1/messages/count_tokens", post(v1::count_tokens))
        .route("/v1/models", get(v1::models_for_desktop))
        .route_layer(middleware::from_fn(crate::middleware::v1_auth_middleware))
}

fn core_router() -> AppRouter {
    Router::new()
        .route("/v1/chat/completions", post(v1::chat_completions))
        .route("/v1/responses", post(v1::responses))
        .route("/v1/messages", post(v1::messages))
        .route("/v1/messages/count_tokens", post(v1::count_tokens))
        .route("/v1/models", get(v1::models))
        .route("/v1beta/models/:model_and_action", post(v1::gemini))
        .route("/v1beta/:model_and_action", post(v1::gemini))
        .route_layer(middleware::from_fn(crate::middleware::v1_auth_middleware))
        .nest(&format!("/{DESKTOP_SEGMENT}"), desktop_router())
        .route("/api/auth/web-session", post(auth::handle_web_session))
        .route("/api/auth/login", post(auth::handle_login))
        .route("/api/auth/logout", post(auth::handle_logout))
        .route("/api/auth/me", get(auth::handle_me))
        .route("/api/auth/credentials", post(auth::handle_update_credentials))
        .route(
            "/api/keys",
            get(keys::list_api_keys).post(keys::create_api_key),
        )
        .route(
            "/api/keys/:id",
            put(keys::update_api_key).delete(keys::delete_api_key),
        )
        .route(
            "/api/accounts",
            get(accounts::list_accounts_with_balance).post(accounts::create_account),
        )
        .route(
            "/api/accounts/:id",
            put(accounts::update_account).delete(accounts::delete_account),
        )
        .route("/api/accounts/:id/key", get(accounts::get_account_key))
        .route("/api/accounts/:id/balance", get(accounts::get_account_balance))
        .route(
            "/api/accounts/:id/export",
            get(accounts::export_account_usage),
        )
        .route("/api/models/summary", get(models::get_models_summary))
        .route("/api/models/route-history", get(models::summary::route_history))
        .route("/api/models/available", get(models::get_available_models))
        .route("/api/models/available/stream", get(models::stream_available_models))
        .route(
            "/api/models/aliases",
            get(models::get_model_aliases).post(models::set_model_alias),
        )
        .route(
            "/api/models/aliases/:id",
            delete(models::delete_model_alias),
        )
        .route("/api/models/disabled", post(models::set_model_disabled))
        .route(
            "/api/aggregate-aliases",
            get(models::list_aggregate_aliases).post(models::set_aggregate_alias),
        )
        .route(
            "/api/aggregate-aliases/:id/active",
            post(models::set_aggregate_active),
        )
        .route(
            "/api/aggregate-aliases/:id/lock",
            post(models::set_aggregate_lock),
        )
        .route(
            "/api/aggregate-aliases/:id",
            delete(models::delete_aggregate_alias),
        )
        .route("/api/dashboard", get(dashboard::get_dashboard))
        .route("/api/models/health", get(models::get_models_health))
        .route(
            "/api/models/test-queue/status",
            get(models::get_test_queue_status),
        )
        .route("/api/models/test-all", post(models::start_test_queue))
        .route("/api/models/test", post(models::test_model))
        .route("/api/activity", get(usage::get_activity))
        .route("/api/activity/:id", get(usage::get_activity_detail))
        .route("/api/stats", get(stats::get_stats))
        .route("/api/stats/logs", get(stats::get_stats_logs))
        .route("/api/stats/perf", get(stats::get_live_perf))
        .route("/api/stats/performance", get(stats::get_performance))
        .route(
            "/api/model-prices",
            get(model_prices::list_model_prices).put(model_prices::set_model_price),
        )
        .route(
            "/api/model-prices/refresh",
            post(model_prices::refresh_model_prices),
        )
        .route("/api/health", get(health::get_health_status))
        .route("/api/system/tools", get(system::get_installed_tools))
        .route(
            "/api/system/claude-settings",
            get(system::get_claude_settings).post(system::apply_claude_settings),
        )
        .route(
            "/api/system/claude-backups",
            get(system::list_claude_backups)
                .post(system::restore_claude_backup)
                .delete(system::delete_claude_backup),
        )
        .route(
            "/api/system/codex-settings",
            get(system::get_codex_settings).post(system::apply_codex_settings),
        )
        .route(
            "/api/system/codex-backups",
            get(system::list_codex_backups)
                .post(system::restore_codex_backup)
                .delete(system::delete_codex_backup),
        )
        .route(
            "/api/system/codex-import",
            post(system::import_codex_auth),
        )
        .route(
            // 设备码登录：POST 发起 / GET 看进度（不带 session_id 时列全部，刷新页面接得回去）。
            "/api/system/codex-device",
            post(system::start_codex_device_login).get(system::get_codex_device_login),
        )
        .route(
            "/api/system/codex-device-cancel",
            post(system::cancel_codex_device_login),
        )
        .route(
            // Gemini Pro：授权码 + PKCE。start 发授权链接，complete 提授权码，
            // import 接收粘贴的 Antigravity 凭据文件/OAuth JSON；GET 用于刷新页面接回会话。
            "/api/system/gemini-login",
            post(system::start_gemini_login).get(system::get_gemini_login),
        )
        .route(
            "/api/system/gemini-login/complete",
            post(system::complete_gemini_login),
        )
        .route(
            "/api/system/gemini-login/import",
            post(system::import_gemini_creds),
        )
        .route(
            "/api/system/gemini-login-cancel",
            post(system::cancel_gemini_login),
        )
        .route(
            // Codex 模型清单的客户端版本：状态 / 发现 / 应用 / 批量建别名 / 清空 pin。
            // 运行期状态在独立表 `codex_update_state`，不混进 /api/settings。
            "/api/system/codex-update",
            get(system::get_codex_update),
        )
        .route(
            "/api/system/codex-update/check",
            post(system::check_codex_update),
        )
        .route(
            "/api/system/codex-update/apply",
            post(system::apply_codex_update),
        )
        .route(
            "/api/system/codex-update/aliases",
            post(system::create_codex_aliases),
        )
        .route(
            "/api/system/codex-update/reset",
            post(system::reset_codex_version),
        )
        .route(
            "/api/system/gemini-settings",
            get(system::get_gemini_settings).post(system::apply_gemini_settings),
        )
        .route(
            "/api/system/gemini-backups",
            get(system::list_gemini_backups)
                .post(system::restore_gemini_backup)
                .delete(system::delete_gemini_backup),
        )
        .route(
            "/api/settings",
            get(settings::get_settings).put(settings::update_settings),
        )
        .route("/api/settings/reset", post(settings::purge_database))
        .route("/api/export", get(settings::export_config))
        .route("/api/import", post(settings::import_config))
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .fallback(fallback)
}

pub fn app(state: AppState) -> AppRouter {
    let base = state.base_path.clone();
    let tui_tx = state.tui_tx.clone();
    let core = core_router()
        .layer(middleware::from_fn(crate::middleware::ui_auth_middleware));
    let router = if base.is_empty() {
        core.layer(Extension(state.clone()))
    } else {
        Router::new()
            .merge(core.clone().layer(Extension(state.clone())))
            .nest(&base, core.layer(Extension(state.clone())))
    };
    router
        .layer(cors_layer())
        .layer(TraceLayer::new_for_http())
        .layer(RequestLogLayer { tui_tx, base_path: base })
}

fn cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(Any)
}

async fn fallback(OriginalUri(uri): OriginalUri, Extension(state): Extension<AppState>) -> Response {
    let path = uri.path();
    let base = state.base_path.as_str();
    let eff = if base.is_empty() {
        path
    } else if path == base {
        "/"
    } else if let Some(s) = path.strip_prefix(base) {
        if s.is_empty() { "/" } else { s }
    } else {
        path
    };
    if eff.starts_with("/api/") || eff.starts_with("/v1/") {
        return crate::error::not_found();
    }
    crate::static_ui::serve_spa_with_base(path, base).await
}

pub async fn serve(addr: std::net::SocketAddr, state: AppState) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, with_v1_normalize(app(state))).await?;
    Ok(())
}

/// 给 Router 套上 /v1/v1 归一化层并转成 make service。必须包在 Router **之外**
/// —— axum 的路由匹配先于 middleware 执行,middleware 里改 path 不会重新路由。
pub fn with_v1_normalize(
    router: AppRouter,
) -> axum::routing::IntoMakeService<V1Normalize<AppRouter>> {
    use axum::{body::Body, ServiceExt};
    axum::ServiceExt::<http::Request<Body>>::into_make_service(V1NormalizeLayer.layer(router))
}

pub async fn test_state() -> AppState {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("failed to create in-memory test database");
    llmux_core::db::init_db(&pool)
        .await
        .expect("failed to init test database");
    AppState {
        pool,
        master_key: "test-master-key".to_string(),
        data_dir: std::path::PathBuf::from("."),
        base_path: String::new(),
        test_queue: Arc::new(Mutex::new(TestQueueState::default())),
        dispatch_router: Arc::new(Mutex::new(DispatchRouter::default())),
        aggregate_router: Arc::new(Mutex::new(AggregateRouter::default())),
        models_cache: Arc::new(Mutex::new(None)),
        tui_tx: None,
        auth_cache: Arc::new(Mutex::new(HashMap::new())),
        model_cache: Arc::new(Mutex::new(HashMap::new())),
        aggregate_cache: Arc::new(Mutex::new(HashMap::new())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        codex_device_logins: Arc::new(Mutex::new(HashMap::new())),
        gemini_logins: Arc::new(Mutex::new(HashMap::new())),
        cache_breakpoint_unsupported: Arc::new(Mutex::new(HashSet::new())),
        usage_estimate_accounts: Arc::new(Mutex::new(HashSet::new())),
        usage_writer: Default::default(),
        balance_probe_slots: Arc::new(tokio::sync::Semaphore::new(2)),
    }
}


// Trim in batches so a burst of distinct names does not scan the map on every miss.
pub(crate) fn cache_insert<T>(cache: &mut HashMap<String, T>, key: String, value: T, expiry: impl Fn(&T) -> Instant) {
    const LIMIT: usize = 512;
    if cache.len() >= LIMIT && !cache.contains_key(&key) {
        let now = Instant::now();
        cache.retain(|_, entry| expiry(entry) > now);
        if cache.len() >= LIMIT {
            let mut deadlines: Vec<_> = cache.values().map(&expiry).collect();
            let cutoff = *deadlines.select_nth_unstable(LIMIT / 8 - 1).1;
            let mut remove = LIMIT / 8;
            cache.retain(|_, entry| {
                if remove == 0 || expiry(entry) > cutoff { return true; }
                remove -= 1;
                false
            });
        }
    }
    cache.insert(key, value);
}

impl AppState {
    pub async fn resolve_model_cached(&self, model_name: &str) -> anyhow::Result<ModelResolution> {
        let key = llmux_core::dispatcher::sanitize_model_name(model_name);
        if let Some(cached) = self.model_cache.lock().unwrap().get(&key).cloned() {
            if cached.expires > Instant::now() {
                return Ok(cached.resolution);
            }
        }
        let res = llmux_core::dispatcher::resolve_model(&self.pool, &key).await?;
        let mut guard = self.model_cache.lock().unwrap();
        cache_insert(&mut guard, key, CachedModel { resolution: res.clone(), expires: Instant::now() + HOT_CACHE_TTL }, |v| v.expires);
        Ok(res)
    }
    pub async fn resolve_aggregate_cached(&self, model_name: &str) -> anyhow::Result<Option<AggregateResolution>> {
        let key = llmux_core::dispatcher::sanitize_model_name(model_name);
        // Aggregate lookup bypasses model_cache; use its own TTL cache.
        // 命中后 active / locked 仍然要按**内存路由**的实时值刷新一次：这两项是运行时
        // 状态（探活和流量迁移随时改），不是配置，整份缓存会把迁移前的起点钉住最多
        // HOT_CACHE_TTL（60s）。那样请求侧会按旧起点分派，日志里 `V=` 落后于状态机，
        // 而这些请求在旧候选上的成功又会被记成「迁回旧位置」的确认 —— 三次就把探活刚
        // 抬上去的位置原地打回（2026-11-21 生产 `os` 每轮 ping-pong 的根因：探活
        // `migrated -> 0` 之后紧接着 3 条 `V=1` 的派发，然后 `V migrated -> 1`）。
        let cached_hit = {
            let cache = self.aggregate_cache.lock().unwrap();
            cache
                .get(&key)
                .filter(|c| c.expires > Instant::now())
                .map(|c| c.resolution.clone())
        };
        if let Some(mut res) = cached_hit {
            if let Some(r) = res.as_mut() {
                let router = self.aggregate_router.lock().unwrap();
                if let Some(e) = router.entries.get(&key) {
                    r.active = e.active.min(r.candidates.len().saturating_sub(1));
                    r.locked = e.locked;
                }
            }
            return Ok(res);
        }
        // read active without holding aggregate lock across await
        let active = self.aggregate_router.lock().unwrap().get_active(&key);
        // Need to snapshot router map; easiest is to clone needed state first, then call DB helper with a temp router
        // To avoid holding lock across DB, build a minimal AggregateRouter snapshot
        let snapshot = {
            let guard = self.aggregate_router.lock().unwrap();
            let mut tmp = AggregateRouter::default();
            if let Some(e) = guard.entries.get(&key) {
                tmp.entries.insert(key.clone(), e.clone());
            }
            tmp
        };
        let res = llmux_core::aggregate::resolve_aggregate(&self.pool, &key, &snapshot).await?;
        // reconcile active from live router (may have changed). 内存无 entry 时
        // resolve_aggregate 已回退到库里的 active_idx（C-A3），这里不得再用
        // get_active().unwrap_or(0) 覆盖回去 —— 否则重启后第一次请求永远从 0 开始。
        let res = if let Some(mut r) = res {
            let mut router = self.aggregate_router.lock().unwrap();
            if router.entries.contains_key(&key) {
                r.active = router.get_active(&key).min(r.candidates.len().saturating_sub(1));
            } else {
                // C-A3 + C-B2：内存没有 entry（重启后第一次请求）时 active 和 locked
                // 都要从库恢复。此前只恢复 active —— locked 要等探活跑到那一轮才写内存，
                // 在那之前已锁定的别名在请求侧是裸的，会被照常迁移（实测 of 重启后
                // 10:12 / 10:37 两次 V migrated，而它的 lock 是 10-15 设的）。
                router.seed_active_if_absent(&key, r.active, r.candidates.len(), r.locked);
            }
            Some(r)
        } else { None };
        let _ = active; // keep for future probe logic
        cache_insert(&mut self.aggregate_cache.lock().unwrap(), key, CachedAggregate { resolution: res.clone(), expires: Instant::now() + HOT_CACHE_TTL }, |v| v.expires);
        Ok(res)
    }
    pub fn invalidate_aggregate_cache(&self, alias: &str) {
        let key = llmux_core::dispatcher::sanitize_model_name(alias);
        self.aggregate_cache.lock().unwrap().remove(&key);
        self.model_cache.lock().unwrap().remove(&key);
        llmux_core::smart_route::invalidate_alias(alias);
    }
    pub fn invalidate_model_cache(&self, alias: &str) {
        let key = llmux_core::dispatcher::sanitize_model_name(alias);
        self.model_cache.lock().unwrap().remove(&key);
        self.aggregate_cache.lock().unwrap().remove(&key);
        llmux_core::smart_route::invalidate_alias(alias);
    }
    pub fn clear_auth_cache(&self) {
        self.auth_cache.lock().unwrap().clear();
    }

    /// Whether the `prompt_cache_breakpoint` marker may still be sent to this
    /// provider. Once an upstream rejects it, we stop tagging parts for it.
    pub fn cache_breakpoint_ok(&self, provider_id: &str) -> bool {
        !self
            .cache_breakpoint_unsupported
            .lock()
            .unwrap()
            .contains(provider_id)
    }

    /// Record that this provider rejected the `prompt_cache_breakpoint` marker;
    /// future requests routed to it are converted without it.
    pub fn note_cache_breakpoint_unsupported(&self, provider_id: &str) {
        self.cache_breakpoint_unsupported
            .lock()
            .unwrap()
            .insert(provider_id.to_string());
    }

    /// 该账户的上游 usage 是否已知不可信（`usage_estimate_accounts` 命中）。
    /// 命中时下发客户端的 prompt 侧 token 数改用本地估算；落库日志仍记上游原值。
    pub fn usage_estimate_enabled(&self, account_id: i64) -> bool {
        self.usage_estimate_accounts.lock().unwrap().contains(&account_id)
    }

    /// 用设置里的新值替换内存快照（`PUT /api/settings` 命中该键时调用）。
    pub fn set_usage_estimate_accounts(&self, ids: HashSet<i64>) {
        *self.usage_estimate_accounts.lock().unwrap() = ids;
    }

    /// 从 settings 表读 `usage_estimate_accounts` 并刷新内存快照。
    /// 取值支持 `"64,63"`、`[64,63]`、单个数字；无法识别的片段直接跳过 ——
    /// 一条写错的设置不该让网关拒绝启动。
    pub async fn reload_usage_estimate_accounts(&self) -> anyhow::Result<()> {
        let settings = llmux_core::settings::SettingsService::new(self.pool.clone())
            .get_all()
            .await?;
        let ids = parse_usage_estimate_accounts(settings.get("usage_estimate_accounts"));
        self.set_usage_estimate_accounts(ids);
        Ok(())
    }
}

/// 解析 `usage_estimate_accounts`：逗号分隔字符串、数字数组、单个数字都认。
pub fn parse_usage_estimate_accounts(value: Option<&Value>) -> HashSet<i64> {
    let mut ids = HashSet::new();
    let mut push = |item: &Value| {
        if let Some(id) = item.as_i64() {
            if id > 0 {
                ids.insert(id);
            }
        } else if let Some(text) = item.as_str() {
            for part in text.split(',') {
                if let Ok(id) = part.trim().parse::<i64>() {
                    if id > 0 {
                        ids.insert(id);
                    }
                }
            }
        }
    };
    match value {
        Some(Value::Array(items)) => items.iter().for_each(&mut push),
        Some(other) => push(other),
        None => {}
    }
    ids
}

pub fn normalize_gateway_uri(uri: &Uri) -> Uri {
    let original = uri.to_string();
    if original.contains("/v1/v1/") {
        original
            .replace("/v1/v1/", "/v1/")
            .parse()
            .unwrap_or_else(|_| uri.clone())
    } else {
        uri.clone()
    }
}

pub fn method_not_allowed() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(path: &str) -> String {
        normalize_gateway_uri(&path.parse().unwrap()).to_string()
    }

    #[test]
    fn normalize_gateway_uri_collapses_double_v1() {
        assert_eq!(n("/llmux/v1/v1/messages"), "/llmux/v1/messages");
        assert_eq!(n("/llmux/v1/v1/messages/count_tokens"), "/llmux/v1/messages/count_tokens");
        assert_eq!(n("/v1/v1/models"), "/v1/models");
        assert_eq!(n("/v1/v1/chat/completions?x=1"), "/v1/chat/completions?x=1");
        assert_eq!(n("/v1/messages"), "/v1/messages");
        assert_eq!(n("/api/health"), "/api/health");
    }

    #[test]
    fn parse_usage_estimate_accounts_accepts_all_documented_shapes() {
        use serde_json::json;
        // 逗号分隔字符串（设置面板实际写的形式）。
        assert_eq!(
            parse_usage_estimate_accounts(Some(&json!("64, 63"))),
            HashSet::from([64, 63])
        );
        // 数字数组。
        assert_eq!(
            parse_usage_estimate_accounts(Some(&json!([7, 8]))),
            HashSet::from([7, 8])
        );
        // 单个数字。
        assert_eq!(
            parse_usage_estimate_accounts(Some(&json!(9))),
            HashSet::from([9])
        );
        // 没设置 / 空串 —— 谁都不标记：默认行为必须是「原样转发上游 usage」。
        assert!(parse_usage_estimate_accounts(None).is_empty());
        assert!(parse_usage_estimate_accounts(Some(&json!(""))).is_empty());
    }

    #[test]
    fn parse_usage_estimate_accounts_skips_garbage_instead_of_panicking() {
        use serde_json::json;
        // 写错一条设置不能让网关起不来：非数字、0、负数都跳过，同段里合法的照收。
        assert_eq!(
            parse_usage_estimate_accounts(Some(&json!("64,abc,0,-3"))),
            HashSet::from([64])
        );
        assert_eq!(
            parse_usage_estimate_accounts(Some(&json!(["12", null, "x"]))),
            HashSet::from([12])
        );
    }
}

#[tokio::test]
async fn resolution_caches_stay_bounded_under_distinct_model_names() {
    let state = test_state().await;
    for i in 0..600 {
        let key = format!("model-{i}");
        state.resolve_model_cached(&key).await.unwrap();
        state.resolve_aggregate_cached(&key).await.unwrap();
    }
    let ordinary = state.model_cache.lock().unwrap().len();
    let aggregate = state.aggregate_cache.lock().unwrap().len();
    assert!(ordinary <= 512 && aggregate <= 512, "ordinary={ordinary} aggregate={aggregate}");
    let key = "model-599";
    assert!(state.model_cache.lock().unwrap().contains_key(key));
    assert!(state.aggregate_cache.lock().unwrap().contains_key(key));
}

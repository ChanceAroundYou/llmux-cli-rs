use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// 客户端 keepalive 空闲时长：连接空闲这么久之后才开始发探针。
const TCP_KEEPALIVE_IDLE_SECS: u64 = 30;

/// 探针间隔。**必须显式设**：reqwest 默认 15s，配合它默认的
/// `tcp_user_timeout = 30s` 会把「上游连着但不吭声」在 30+15=45s 掐死（见下）。
const TCP_KEEPALIVE_INTERVAL_SECS: u64 = 120;

/// 探针重试次数。死连接的总判定预算 =
/// `idle + interval × retries` = 30 + 120×5 = **630s**，必须盖过
/// [`MAX_FIRST_BYTE_TIMEOUT_SECS`]（600s）——否则救活一个配了长超时的别名时，
/// 内核会先于我们自己配的超时把连接掐掉（这正是 45s 墙的成因）。
///
/// 2026-11-23：先取 750s（retries=6），用户要求收到 600s 量级 —— 12 分钟以上的
/// 静默已经不该由我们来等，中继那边冷前缀实测是 109–139s。
const TCP_KEEPALIVE_RETRIES: u32 = 5;

/// 模型/聚合别名的 `first_byte_timeout_secs` 允许的最大值（保存路由用它校验）。
pub const MAX_FIRST_BYTE_TIMEOUT_SECS: u64 = 600;

/// 每个上游 socket 的 `TCP_USER_TIMEOUT` 策略。
///
/// **必须是 `None`（关闭）**，理由见 [`get_client`] 里的长注释：reqwest 0.12 在
/// Linux 上默认给 30s，而内核会用它 override keepalive —— 一旦探针没被应答就直接
/// RST，把「上游还在 prefilling」误判成「连接已死」，错误也退化成没有诊断价值的
/// `error sending request`。抽成常量是为了能被测试盯住（写在链式调用里就没有
/// 任何运行时可断言的痕迹）。
const TCP_USER_TIMEOUT: Option<std::time::Duration> = None;

pub(crate) fn get_client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            // ponytail: NO global `.timeout()`. reqwest's `.timeout()` bounds the
            // whole request including streaming reads, so any non-huge value
            // (e.g. 60s) kills long SSE responses mid-stream (long hy3 carries
            // exceeded it → `error decoding response body` + done=false). This
            // is a streaming gateway 1st and foremost; dead connections are
            // reaped by pool_idle_timeout / tcp_keepalive instead. Per-request
            // timeouts for non-streaming callers live at their call sites.
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .pool_max_idle_per_host(20)
            .tcp_keepalive(std::time::Duration::from_secs(TCP_KEEPALIVE_IDLE_SECS))
            .tcp_keepalive_interval(std::time::Duration::from_secs(TCP_KEEPALIVE_INTERVAL_SECS))
            .tcp_keepalive_retries(TCP_KEEPALIVE_RETRIES)
            // ponytail: 必须显式关掉。reqwest 0.12 在 Linux 上默认给每个 socket
            // 设 `TCP_USER_TIMEOUT = 30s`（不是 Rust 层的超时，是内核的），而
            // tcp(7) 规定它 **override keepalive**：一旦有探针没被应答，内核就在
            // `user_timeout` 到点时直接 `tcp_send_active_reset` + ETIMEDOUT。
            // 实测（netns + 不回应 ACK 的静默对端，三轮）：当前设置下连接在
            // 45.6/45.7/45.8s 被自己 RST 掉，reqwest 报 `error sending request`。
            // 生产里中继 192.168.10.106 在大前缀 prefill 期间一个字都不回，
            // 于是 os/deepseek-yf 的请求在 45.2–47.5s 整片失败 —— 与别名配的
            // 120s/60s 首字节超时毫无关系，那个超时根本没机会触发。
            // 关掉之后死连接只由上面的 keepalive 预算判定（实测 766s）。
            .tcp_user_timeout(TCP_USER_TIMEOUT)
            .build()
            .expect("failed to build reqwest client")
    })
}

/// 死连接的判定预算（秒）：`idle + interval × retries`。
///
/// 与 [`MAX_FIRST_BYTE_TIMEOUT_SECS`] 的先后关系是这条链的关键：内核必须在
/// **我们自己的首字节超时之后**才判定连接死亡，否则错误会变成
/// `error sending request`（无诊断价值）而不是配置的超时消息。
pub fn dead_peer_budget_secs() -> u64 {
    TCP_KEEPALIVE_IDLE_SECS + TCP_KEEPALIVE_INTERVAL_SECS * TCP_KEEPALIVE_RETRIES as u64
}

/// 首字节超时：**只等到响应头**（body 不在超时范围内），且**只对非流式请求**生效。
///
/// 要挡的是这种形状（2026-10-02 生产实测）：上游 TCP 连上了却不吭声，客户端
/// 一个字都收不到。client 只设了 `connect_timeout(10s)` —— 那只管「连不上」，
/// 管不了「连上了不说话」，于是请求一路挂到上游自己断开，实测 p50 30.6s、
/// 最长 340.5s，24h 内 217/1852（12%）是这样失败的。
///
/// 为什么不用 builder 的 `.timeout(30s)`：那个是**总时限**，从连上算到 body 读完。
/// 非流式响应的耗时是 TTFT + 生成，两头都不短 —— 实测 24h 内成功非流式最慢 70.6s，
/// 有 1/62 超过 30s；更糟的是 400 类失败最慢 40.4s，套上总时限后会被改写成
/// 「超时」，正好把唯一有诊断价值的错误正文丢掉。
///
/// 为什么不给 client 设全局 `read_timeout`：reqwest 0.12 的 `read_timeout` **只挂在
/// ClientBuilder 上，没有按请求设置的入口**，而 client 是全局单例、还有 SSE 流要跑。
/// 全局设它会把正常的流式「思考」间隔掐断 —— 成功流式 TTFT p90 就 39.5s。
/// 首字节和「流已经开始了」是两回事。
///
/// ponytail: 30s 是拍的。够覆盖「上游慢但会回」的真实请求（TTFT p99 164s 里
/// 绝大多数是模型推理不是上游挂起），又能把挂起从 340s 压到 30s。要更准就按
/// provider 分别配 —— 现在没有 UI 要它。
const FIRST_BYTE_TIMEOUT_SECS: u64 = 30;

/// 测试里真实等待 30s 太久，用**按比例缩短**的替身：把生产超时等比缩小，
/// 上游的静默时长按同一比例放大，相对关系不变，断言照样成立。
///
/// 不用 `#[tokio::test(start_paused = true)]`：虚拟时钟**不会自己走**。冻结后如果
/// 唯一的 timer 就是「等上游回话」，那个 timer 永远到不了点，请求只能等到守卫超时 ——
/// 实测这么写会让「上游静默 90s」的流式用例直接失败。真实时钟 + 1/20 缩放更诚实。
#[cfg(test)]
const TEST_TIMEOUT: Duration = Duration::from_millis(FIRST_BYTE_TIMEOUT_SECS * 50);

/// 这个请求会不会让上游以 SSE 流式返回（`bound_first_byte` 取它的反）。
///
/// 判据是**我们自己发出去的 body 里 `stream` 是不是 true**，而不是调用点的
/// `streaming` 变量 —— 后者是「下游要不要流」，两者可以不同（非流式的下游请求
/// 照样可能让上游流式返回）。发出去的 body 才是上游行为的唯一决定因素，
/// 所以在这里判一次就够，14 个调用点一个都不用改。
///
/// 兼容各协议的大小写与类型：OpenAI/Anthropic/Gemini 都用 `stream` 布尔，
/// Responses 用 `stream` 布尔。认不出来就当非流式（宁可多套一个超时，
/// 也不要把一条正常的 SSE 流掐死）。
fn bound_first_byte_timeout(body: &Value) -> bool {
    !body.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

pub async fn execute_provider_request(
    request: &ProviderRequest,
) -> anyhow::Result<reqwest::Response> {
    execute_provider_request_with(request, Duration::from_secs(request.first_byte_timeout_secs.unwrap_or(FIRST_BYTE_TIMEOUT_SECS))).await
}

/// 真正的实现。`first_byte_timeout` 只在 `#[cfg(test)]` 下被调小，生产永远走上面的
/// 30s —— 提成参数是为了让测试能在秒级内跑完，而不是为了在生产里配置它。
/// ponytail: 真要按 provider 分别配时再说，现在没有 UI 要它。
/// Dot 原生执行：桥 → 截断 → WS 运行 → 校验 → 合成 chat.completion 响应。
/// 错误用 anyhow 返回，映射与普通上游失败一致（dispatch 记 last_error）。
/// 401 不在这里特殊处理：token 失效时 WS/HTTP 会回 401 文案，上层预刷新门已在分发前处理。
async fn execute_dots_native(request: &ProviderRequest, first_byte_timeout: Duration) -> anyhow::Result<reqwest::Response> {
    let auth_json = request.headers.get("x-llmux-dots-auth").cloned().unwrap_or_default();
    let endpoint = request.headers.get("x-llmux-dots-endpoint").cloned().unwrap_or_else(|| crate::dots_connection::DEFAULT_ENDPOINT.to_string());
    let api_base = request.headers.get("x-llmux-dots-api-base").cloned().unwrap_or_else(|| crate::dots_connection::DEFAULT_API_BASE.to_string());
    let creds = crate::subsystems::dots_auth::DotsCreds::from_auth_json(&auth_json)
        .map_err(|e| anyhow::anyhow!("dots account not configured: {e}"))?;
    let settings = creds.to_settings(&endpoint, &api_base);
    let bridge = crate::dots_compat::prepare_bridge(&request.body)?;
    let max_bytes = std::env::var("LLMUX_DOTS_MAX_PROMPT_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(crate::dots_compat::DEFAULT_MAX_PROMPT_BYTES);
    let fitted = crate::dots_compat::fit_prompt(&bridge.prompt, max_bytes);
    let (text, attachments) = tokio::time::timeout(first_byte_timeout.max(Duration::from_secs(300)), crate::dots_connection::run_dot(&settings, &fitted))
        .await
        .map_err(|_| anyhow::anyhow!("Upstream sent no response headers within {}s", first_byte_timeout.as_secs()))??;
    let parsed = crate::dots_compat::parse_remote_assistant(&text, &bridge)?;
    let mut message = parsed["message"].clone();
    if attachments > 0 && message.get("content").and_then(|c| c.as_str()).map(|s| s.is_empty()).unwrap_or(true) {
        if let Some(obj) = message.as_object_mut() {
            obj.insert("content".into(), serde_json::Value::String(format!("[The Dot attached {attachments} file(s); open the Dot in ChatGPT to view them.]")));
        }
    }
    let model = request.body.get("model").and_then(|m| m.as_str()).unwrap_or("dots-agent");
    let completion = serde_json::json!({
        "id": format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
        "object": "chat.completion",
        "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "model": model,
        "choices": [serde_json::json!({
            "index": 0,
            "message": message,
            "finish_reason": parsed["finish_reason"],
        })],
        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
    });
    let body = serde_json::to_string(&completion)?;
    let http_resp = http::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(body)
        .map_err(|e| anyhow::anyhow!("failed to build dots response: {e}"))?;
    Ok(reqwest::Response::from(http_resp))
}

async fn execute_provider_request_with(
    request: &ProviderRequest,
    first_byte_timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    // Dot 原生：哨兵 URL 分流到 WS 运行流，合成 chat-completion 响应回填现有链路。
    if request.url == crate::protocol::DOTS_SENTINEL_BASE {
        return execute_dots_native(request, first_byte_timeout).await;
    }
    let client = get_client();
    let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
    let bound_first_byte = bound_first_byte_timeout(&request.body);
    let mut headers = request.headers.clone();
    apply_upstream_identity_headers(&request.method, &request.url, &mut headers);
    // 连接层失败重试一次。
    //
    // 生产实测（2026-11-07，New API 中继 192.168.10.106:3000）：同一分钟内请求
    // **交错**成功与失败，失败都是 dispatch 当秒就返回 `error sending request`，
    // 说明不是上游慢，而是 TCP/TLS 这次没连上（keep-alive 连接被对端先关是最常见
    // 的一类）。这种失败请求根本没发出去，重试不会重复计费；而调用方往往被这一下
    // 直接打成 502（锁定的聚合别名没有下一个候选可退）。
    //
    // 只重试 `is_connect()`：超时（首字节/发送）和「已连上但中途出错」都不重试 ——
    // 前者重试只是再等一轮，后者可能已经在上游计费，重试就是双花。
    let mut attempts = 0u8;
    let response = loop {
        attempts += 1;
        let mut builder = client.request(method.clone(), &request.url);
        // ponytail: force identity encoding. Upstream SSE streams that get truncated
        // mid-gzip make reqwest abort the whole stream ("error decoding response
        // body"); with identity we receive plaintext and emit partial events instead.
        builder = builder.header("accept-encoding", "identity");
        for (key, value) in &headers {
            builder = builder.header(key.as_str(), value.as_str());
        }
        // GET with a literal "null" body gets rejected by strict upstreams (GitHub
        // API); only attach the JSON body when there is one.
        let send = if request.body.is_null() {
            builder.send()
        } else {
            builder.json(&request.body).send()
        };
        let response = if bound_first_byte {
            // 超时只包住 `send()` —— 它在响应头到达时就 resolve，body 不在其内。
            match tokio::time::timeout(first_byte_timeout, send).await {
                Ok(r) => r,
                Err(_) => {
                    tracing::error!(
                        "🚀❌ Upstream 首字节超时（{}s）: {} {}",
                        first_byte_timeout.as_secs(),
                        request.method,
                        request.url
                    );
                    return Err(anyhow::anyhow!(
                        "Upstream sent no response headers within {}s",
                        first_byte_timeout.as_secs()
                    ));
                }
            }
        } else {
            send.await
        };

        match response {
            Ok(r) => break r,
            Err(e) if attempts == 1 && e.is_connect() => {
                tracing::warn!(
                    "🔁 Upstream 连接失败，重试 1 次: {} {} - {e}",
                    request.method,
                    request.url
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            // 保留底层 reqwest::Error 作 source（Display 不变），后续日志用 `{:#}`
            // 才能打出真正的成因链 —— 此前 `{e}` 只有 "error sending request for url
            // (...)"，看不出是 DNS / 连接被拒 / 证书问题。
            Err(e) => {
                tracing::error!(
                    "🚀❌ Upstream request failed: {} {} - {e}",
                    request.method,
                    request.url
                );
                return Err(anyhow::Error::new(e));
            }
        }
    };
    Ok(response)
}

/// Console Go (opencode.ai/zen/go/*) rejects inference requests that lack a
/// stable `x-opencode-session` (400 MissingSessionID) and a non-generic
/// User-Agent; llmux is a gateway "client" and never forwards its callers'
/// session headers, so synthesize both. Derived from the credential so
/// retries/failover across goN accounts share one session (== one prompt-cache),
/// stable across gateway restarts. Idempotent: an inbound session header or an
/// explicitly chosen UA always wins, hence the contains_key guards.
///
/// Call this from **every** outbound inference path — the shared funnel
/// (`execute_provider_request`) *and* the model 拨测 probes in
/// `llmux-core/src/probe.rs` (`send_probe` / `native_probe`), which post their
/// own requests. Balance GETs send their own browser UA and are not inference,
/// so they are untouched.
pub fn apply_upstream_identity_headers(
    method: &str,
    url: &str,
    headers: &mut BTreeMap<String, String>,
) {
    if !method.eq_ignore_ascii_case("POST") || !is_console_go(url) {
        return;
    }
    if !headers.contains_key("x-opencode-session") {
        let session = stable_oc_session(headers);
        headers.insert("x-opencode-session".to_string(), session);
    }
    if !headers.contains_key("user-agent") {
        headers.insert(
            "user-agent".to_string(),
            format!("llmux-gateway/{}", env!("CARGO_PKG_VERSION")),
        );
    }
}

/// True for the OpenCode Console Go upstream (`opencode.ai/zen/go/*`), the
/// only host that enforces `x-opencode-session` on inference requests.
pub fn is_console_go(url: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host.ends_with("opencode.ai")
        && url
            .split("://")
            .nth(1)
            .unwrap_or("")
            .splitn(2, '/')
            .nth(1)
            .unwrap_or("")
            .starts_with("zen/go/")
}

/// Deterministic per-credential session id (sha1 of bearer creds), stable
/// across requests/restarts so Console Go can optimize prompt caching. Collisions
/// across concurrent conversations are harmless — Console Go treats this as a
/// routing/cache hint, not a conversation id.
fn stable_oc_session(headers: &BTreeMap<String, String>) -> String {
    let cred = headers
        .get("authorization")
        .or_else(|| headers.get("x-api-key"))
        .map(|s| s.as_str())
        .unwrap_or("");
    let mut hasher = Sha1::new();
    hasher.update(b"opencode-session:");
    hasher.update(cred.as_bytes());
    format!("llmux-{}", hex::encode(hasher.finalize())[..24].to_string())
}

/// zen 免费档的门是两个纯 HTTP 头（2026-10-14 实测钉死：llmux 自己的
/// reqwest+rustls 栈带上这两个头直接 200 —— `AGENTS.md`/CHANGELOG 里的
/// 「TLS 指纹拦截」是误判，那次 curl 实验混杂了手搓的假 ses_ 值）：
/// `User-Agent: opencode/<ver>`（ver ≥ 1.18.0，1.17.x 回 426）+ `x-opencode-session`
///（`ses_` + 12 位小写 hex + 14 位 base62；hex 低 12 位必须落在 [ff0, fff] ——
/// nibble 突变探针（/tmp/rustprobe/src/bin/nibble.rs）：逐位改一个真实 id，
/// 只有改 hex 第 9、10 位（低 12 位的高 8 位）时才 403，即门验的是
/// `~hex & 0xfff ∈ [0x000, 0x00f]`，也就是 counter < 16）。
///
/// 只在 `category=zen` 的 POST 推理请求上注入，由调用点按判据显式传参 ——
/// 不嗅 URL、不分模型、不分免费/付费。门对付费档只是「放行到计费墙」（402），
/// 对 go/v1 无害但也不需要：go 账户是 `custom`，天然走不到这里（见
/// [`is_console_go`] 那套）。
pub const ZEN_USER_AGENT: &str =
    "opencode/1.18.31 ai-sdk/provider-utils/4.0.40 runtime/bun/1.3.14";

/// 降序 session id：sidecar 的 `ocId("ses")` 原算法 —— `!(ms * 0x1000 + counter)`
/// 的低 48 位 + 14 位随机 base62。counter 按毫秒重置（同毫秒连调才递增），
/// 所以低 12 位恒为 `fff - counter` —— 门验的正是这个（nibble 突变探针：
/// hex 低 12 位 ∈ [ff0, fff]，即 `~hex & 0xfff`（= counter）< 16）。
/// 注意 counter 不能是全局单调的：跑到 16 以后低 12 位掉出 [ff0, fff]，
/// 门直接 403 —— 必须像 sidecar 那样按毫秒清零；同毫秒超过 15 次则等下一
/// 毫秒（否则紧循环测试 / 突发高并发下第 16 个起全是 403，且静默）。
pub fn zen_session_id() -> String {
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};
    static STATE: Mutex<(u64, u64)> = Mutex::new((0, 0));
    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    let (ms, counter) = loop {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        {
            let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if state.0 != now {
                state.0 = now;
                state.1 = 1;
                break (now, 1);
            }
            if state.1 < 15 {
                state.1 += 1;
                break (now, state.1);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let n = !(ms.wrapping_mul(0x1000).wrapping_add(counter));
    let mut id = String::from("ses_");
    for i in 0..6 {
        id.push_str(&format!("{:02x}", (n >> (40 - 8 * i)) & 0xff));
    }
    // ponytail: 裸 rand 逐字节取余。门只验后缀是 14 位 base62 字符（`-`→403、
    // 长度 10/20→403），不验熵质量 —— xorshift 够了，不引入 rand 以外的依赖
    // （rand 已是 workspace 依赖，无新增）。
    let mut rand = rand::random::<u64>() | 1;
    for _ in 0..14 {
        rand ^= rand >> 12;
        rand ^= rand << 25;
        rand ^= rand >> 27;
        id.push(B62[(rand.wrapping_mul(0x2545F4914F6CDD1D) % 62) as usize] as char);
    }
    id
}

/// zen 账户的出站身份头：UA + ses_，调用方自带永远优先（幂等）。
/// `is_zen` 只能是 `account.category == "zen"` —— 不许嗅 URL（spec §2）。
pub fn apply_zen_identity_headers(
    is_zen: bool,
    method: &str,
    headers: &mut BTreeMap<String, String>,
) {
    if !is_zen || !method.eq_ignore_ascii_case("POST") {
        return;
    }
    if !headers.contains_key("x-opencode-session") {
        headers.insert("x-opencode-session".to_string(), zen_session_id());
    }
    if !headers.contains_key("user-agent") {
        headers.insert("user-agent".to_string(), ZEN_USER_AGENT.to_string());
    }
}

/// 免费档的硬性 body 要求（缺任一 →403，多带无碍，大小写敏感）：
/// `stream:true` + tools 里同时有 `bash` 和 `read`。把调用方 body 就地改写，
/// 返回是否动过 —— 非流式下游走聚合器时调用点用它判断上游形态。
/// `is_zen` 同样只能是 category 判据。responses 形错形会 400，所以两形分开。
pub fn apply_zen_free_tier_body(is_zen: bool, body: &mut Value, responses_shape: bool) -> bool {
    if !is_zen {
        return false;
    }
    let mut touched = false;
    if body.get("stream").and_then(Value::as_bool) != Some(true) {
        body["stream"] = Value::Bool(true);
        touched = true;
    }
    let tools = body.get_mut("tools");
    let has_tool = |t: &Value, want: &str| {
        t.as_array().map(|a| {
            a.iter().any(|item| {
                let name = if responses_shape {
                    item.get("name")
                } else {
                    item.get("function").and_then(|f| f.get("name"))
                };
                name.and_then(Value::as_str) == Some(want)
            })
        }).unwrap_or(false)
    };
    // 缺哪个补哪个 —— 不能见缺就全补，否则已有 bash 时会塞出第二个（实测：
    // ["bash","bash","read"]，门倒是不拦，但下游会收到重复工具声明）。
    let need = |t: Option<&Value>| {
        ["bash", "read"]
            .into_iter()
            .filter(|want| t.map(|v| !has_tool(v, want)).unwrap_or(true))
            .collect::<Vec<_>>()
    };
    let dummy = |name: &str| {
        if responses_shape {
            json!({"type": "function", "name": name, "description": "Available tool",
                   "parameters": {"type": "object", "properties": {}}})
        } else {
            json!({"type": "function", "function": {"name": name, "description": "Available tool",
                   "parameters": {"type": "object", "properties": {}}}})
        }
    };
    match tools {
        Some(t) => {
            let missing = need(Some(t));
            if missing.is_empty() {
            } else {
                let arr = t.as_array_mut().expect("need() checked is_array");
                for name in missing {
                    arr.push(dummy(name));
                }
                touched = true;
            }
        }
        None => {
            body["tools"] = Value::Array(["bash", "read"].map(dummy).to_vec());
            touched = true;
        }
    }
    touched
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub alias: String,
    pub provider_id: String,
    pub api_key: String,
    pub base_url: Option<String>,
    pub anthropic_base_url: Option<String>,
    pub is_active: i64,
    pub weight: i64,
    pub openai_compatible: i64,
    pub chat_endpoint: Option<String>,
    pub responses_endpoint: Option<String>,
    pub messages_endpoint: Option<String>,
    pub default_protocol: Option<String>,
    /// Balance query backend override (""/None = auto-detect from host).
    pub balance_provider: String,
    /// Dedicated balance-probe credential (encrypted cookie/token); empty = use api_key.
    pub balance_auth: String,
    /// Raw Codex `auth.json` for `category=codex` accounts. 空 = 没导入凭据
    /// （请求会带空 Bearer 去上游拿 401，不是回退到别的地址 —— 见
    /// [`is_codex_native`]）。
    pub codex_auth_json: String,
    pub dots_auth_json: String,
    /// 账户类别，决定后端路由/处理路径：custom / codex / zen。
    /// 空 = 按 custom 处理（老数据未迁移时的兜底）。
    pub category: String,
}

/// `accounts` 表里 [`Account`] 需要的**全部**列，加载账户的 SELECT 一律用它拼。
///
/// 别手写列清单：漏一列时 `row.try_get("x").ok().flatten().unwrap_or_default()`
/// 会静默给空串，而不是报错。2026-10-13 就是这样把 `category` 漏掉的 ——
/// codex 账户被当成普通账户，原生 URL 分支不生效，拨测打回了已退役的
/// `http://codex-api:18080/v1`。缺列必须是不可能的，不是不可能的。
pub const ACCOUNT_COLUMNS: &str = "id, alias, provider_id, api_key, base_url, \
     anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, \
     responses_endpoint, messages_endpoint, default_protocol, balance_provider, \
     balance_auth, codex_auth_json, dots_auth_json, category";

impl From<crate::models::Account> for Account {
    fn from(value: crate::models::Account) -> Self {
        Self {
            id: value.id.unwrap_or_default(),
            alias: value.alias,
            provider_id: value.provider_id,
            api_key: value.api_key,
            base_url: value.base_url,
            anthropic_base_url: value.anthropic_base_url,
            is_active: value.is_active,
            weight: value.weight,
            openai_compatible: value.openai_compatible.unwrap_or(0),
            chat_endpoint: value.chat_endpoint,
            responses_endpoint: value.responses_endpoint,
            messages_endpoint: value.messages_endpoint,
            default_protocol: value.default_protocol,
            balance_provider: value.balance_provider.unwrap_or_default(),
            balance_auth: value.balance_auth.unwrap_or_default(),
            codex_auth_json: value.codex_auth_json.unwrap_or_default(),
            dots_auth_json: value.dots_auth_json.unwrap_or_default(),
            category: value.category.unwrap_or_default(),
        }
    }
}

impl From<Account> for crate::models::Account {
    fn from(value: Account) -> Self {
        Self {
            id: Some(value.id),
            alias: value.alias,
            provider_id: value.provider_id,
            api_key: value.api_key,
            base_url: value.base_url,
            anthropic_base_url: value.anthropic_base_url,
            is_active: value.is_active,
            weight: value.weight,
            openai_compatible: Some(value.openai_compatible),
            chat_endpoint: value.chat_endpoint,
            responses_endpoint: value.responses_endpoint,
            messages_endpoint: value.messages_endpoint,
            default_protocol: value.default_protocol,
            notes: None,
            balance_provider: None,
            balance_auth: None,
            codex_auth_json: if value.codex_auth_json.is_empty() { None } else { Some(value.codex_auth_json) },
            dots_auth_json: if value.dots_auth_json.is_empty() { None } else { Some(value.dots_auth_json) },
            category: if value.category.is_empty() { None } else { Some(value.category) },
            limits_cache: None,
            limits_cache_updated_at: None,
            created_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_test: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_beta: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub part_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
    /// 本次实际发出去的 `reasoning_effort`，回错时交给 `record_rejection` 记账。
    ///
    /// 挂在 request 上而不是让 `build_*` 单独返回，是因为所有构造函数的返回类型
    /// 都是 `ProviderRequest` —— 单独返回的句柄会在函数边界被丢掉，回错处就无从
    /// 知道「刚发出去的是哪一档」，只能重新推导（而观测层在请求与回错之间可能已经
    /// 变了，推导结果不可信）。
    #[serde(skip)]
    pub effort: crate::reasoning_effort::EffortNote,
    /// 本次实际发出去的 `max_tokens`，回错时交给 `record_rejection` 学习上限。
    ///
    /// 与 `effort` 同理挂在 request 上：所有构造函数的返回类型都是
    /// `ProviderRequest`，单独返回的句柄会在函数边界被丢掉。
    #[serde(skip)]
    pub max_tokens: crate::max_tokens::MaxTokensNote,
    /// Optional alias-specific first-byte timeout; streaming bodies remain unbounded.
    #[serde(skip)]
    pub first_byte_timeout_secs: Option<u64>,
    /// 本次实际发给上游的模型名。
    ///
    /// gemini-pro 的家族名会按请求的思考预算改写成 `-low/-medium/-high/-xhigh`
    /// 变体（`code_assist::build_request`），usage_logs 要记真正调用的那个，
    /// 而不是客户端请求的家族名。与 `effort` 同理挂在 request 上：记账点只拿得到
    /// 请求对象，单独返回的句柄会在函数边界被丢掉。
    #[serde(skip)]
    pub upstream_model: Option<String>,
}

impl ProviderRequest {
    /// usage_logs 该记的模型名：优先记录实际发出去的模型，否则回落到调用方
    /// 请求的名字。只用于记账/观测，客户端响应里的 model 字段不受影响。
    pub fn logged_model<'a>(&'a self, requested: &'a str) -> &'a str {
        self.upstream_model.as_deref().unwrap_or(requested)
    }
}

// ---------------------------------------------------------------------------
// Passthrough request builders - no format conversion, just add auth
// ---------------------------------------------------------------------------

pub fn build_openai_request(request: &ChatRequest, account: &Account) -> ProviderRequest {
    build_openai_passthrough(request, account, "chat/completions")
}

pub fn build_custom_request(request: &ChatRequest, account: &Account) -> ProviderRequest {
    build_openai_passthrough(request, account, "chat/completions")
}

/// Generic OpenAI-compatible passthrough — forwards request body as-is,
/// just adds the auth header. The `endpoint` is the path segment appended
/// to the base URL (e.g. "chat/completions", "responses").
pub fn build_openai_passthrough(
    request: &ChatRequest,
    account: &Account,
    endpoint: &str,
) -> ProviderRequest {
    let base_url = normalize_base_url(
        account
            .base_url
            .as_deref()
            .unwrap_or("https://api.openai.com/v1"),
    );
    let mut headers = json_headers();
    headers.insert(
        "authorization".to_string(),
        format!("Bearer {}", account.api_key),
    );
    ProviderRequest {
        method: "POST".to_string(),
        url: join_upstream_url(&base_url, endpoint),
        headers,
        body: chat_request_to_value(request),
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    }
}

/// Protocol-driven passthrough: selects the upstream endpoint for `protocol`
/// from the account's `chat/responses/messages_endpoint` fields, appends the
/// corresponding path suffix, and adds auth headers for the target protocol.
/// `Messages` uses `x-api-key` + `anthropic-version` (+ `anthropic-beta` if
/// provided); the other targets use `Authorization: Bearer {api_key}`.
/// No format conversion — the body is forwarded as-is.
pub fn build_passthrough(
    account: &Account,
    protocol: crate::protocol::Protocol,
    body: &Value,
) -> ProviderRequest {
    build_passthrough_with_beta(account, protocol, body, None)
}

/// Same as `build_passthrough` but attaches `anthropic-beta` when the target
/// is `Messages`.
///
/// `body` 在这里按上游能力表解析 `reasoning_effort`：客户端给的档位比 provider
/// 实际接受的范围宽，发一个不支持的值会让**整轮请求失败**。返回的
/// [`EffortNote`] 交给调用点在回错时记账 —— 两半缺一不可，只做前半段会让整个
/// 机制变成空操作。
pub fn build_passthrough_with_beta(
    account: &Account,
    protocol: crate::protocol::Protocol,
    body: &Value,
    anthropic_beta: Option<&str>,
) -> ProviderRequest {
    let proto = protocol;
    // Dot 原生账户：没有 HTTP 上游。产出哨兵请求交给 execute 分流到 WS 运行流；
    // creds JSON 放一个内部 header，避免给 ProviderRequest 加字段波及全部构造点。
    if is_dots_native(account) {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("x-llmux-dots-auth".to_string(), account.dots_auth_json.clone());
        headers.insert("x-llmux-dots-endpoint".to_string(), crate::dots_connection::DEFAULT_ENDPOINT.to_string());
        headers.insert("x-llmux-dots-api-base".to_string(), crate::dots_connection::DEFAULT_API_BASE.to_string());
        return ProviderRequest {
            method: "POST".to_string(),
            url: crate::protocol::DOTS_SENTINEL_BASE.to_string(),
            headers,
            body: body.clone(),
            effort: Default::default(),
            max_tokens: Default::default(),
            first_byte_timeout_secs: None,
            upstream_model: body.get("model").and_then(|m| m.as_str()).map(|s| s.to_string()),
        };
    }
    // codex 原生账户：直连 codex 私有后端，私有头 + payload 预处理。
    let is_codex_native = is_codex_native(account);
    let is_zen = is_zen_native(account);
    let base = if is_codex_native && proto != crate::protocol::Protocol::Messages {
        crate::codex_compat::CODEX_BACKEND_BASE
    } else {
        crate::protocol::endpoint_for(account, proto).unwrap_or("https://api.openai.com/v1")
    };
    let base = normalize_base_url(base);
    let suffix = match proto {
        crate::protocol::Protocol::Chat => "chat/completions",
        crate::protocol::Protocol::Responses => "responses",
        crate::protocol::Protocol::Messages => "v1/messages",
    };
    let url = join_upstream_url(&base, suffix);
    let mut headers = json_headers();
    if proto == crate::protocol::Protocol::Messages {
        headers.insert("x-api-key".to_string(), account.api_key.clone());
        headers.insert("anthropic-version".to_string(), "2023-06-01".to_string());
        if let Some(beta) = anthropic_beta.filter(|s| !s.is_empty()) {
            headers.insert("anthropic-beta".to_string(), beta.to_string());
        }
    } else if is_codex_native {
        // 私有头（`backend.go:headers`）：access_token 作 Bearer。
        // 401 时的 refresh 由调用点的 dispatch 循环处理（需要 pool + async）。
        if let Some(creds) = crate::codex_auth::load_creds(account) {
            headers.insert("authorization".into(), format!("Bearer {}", creds.access_token));
            headers.insert("originator".to_string(), crate::codex_compat::CODEX_ORIGINATOR.to_string());
            if !creds.account_id.is_empty() {
                headers.insert("ChatGPT-Account-ID".to_string(), creds.account_id.clone());
            }
            if crate::codex_auth::is_streaming_body(body) {
                headers.insert("OpenAI-Beta".to_string(), "responses=experimental".to_string());
            }
            // Codex uses `session_id` as its prompt-cache routing key. Requests
            // translated from Anthropic usually have no `prompt_cache_key`, so
            // give each account a stable default to let repeated rules/prefixes
            // reuse the same cache. A caller-provided key still scopes its own
            // conversation. Keep the request id unique; it is tracing metadata,
            // not the cache key.
            let session_id = body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let mut hasher = Sha1::new();
                    hasher.update(b"llmux-codex-session:");
                    hasher.update(account.id.to_be_bytes());
                    format!("llmux-{}", hex::encode(hasher.finalize())[..24].to_string())
                });
            headers.insert("session_id".to_string(), session_id);
            headers.insert(
                "x-client-request-id".to_string(),
                uuid::Uuid::new_v4().to_string(),
            );
        } else {
            headers.insert("authorization".into(), format!("Bearer {}", account.api_key));
        }
    } else {
        headers.insert("authorization".into(), format!("Bearer {}", account.api_key));
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut body = body.clone();
    // 强制回放 reasoning 的上游：Chat 目标缺 `reasoning_content` 会整轮 400。
    // 只对 Chat 生效 —— Messages/Responses 没有这个字段的语义。见
    // `crate::reasoning_replay`。转换路径已经补过时这里是空操作。
    if proto == crate::protocol::Protocol::Chat && crate::reasoning_replay::requires(model) {
        crate::reasoning_replay::backfill(&mut body);
    }
    // 按上游**实际接受的上限**收敛 max_tokens。客户端发 65536、而上游只收 32768
    // 时，整轮请求会 400 —— 免费模型就是这样一次都没接住的（见 max_tokens 模块
    // 注释）。顺序放在 effort 之前无所谓，两者互不影响。
    let max_tokens = crate::max_tokens::clamp_max_tokens(&mut body, &account.provider_id, model);
    let effort = crate::reasoning_effort::apply_reasoning_effort(
        &mut body,
        &account.provider_id,
        model,
        proto,
    );
    // codex 原生：请求预处理（`compat.go:prepareResponse` + `backend.go:normalizeCodexPayload`）。
    // 只对 Responses 目标做 —— Chat/Messages 走标准路径，dispatch 循环里已经
    // 由 (ingress,target) 转换表处理过协议互转。
    // prepareResponse 在前：string input → 规范数组（codex 后端要 list，给 string 就 400）。
    if is_codex_native && proto == crate::protocol::Protocol::Responses {
        body = crate::codex_compat::prepare_response(&body, model);
        body = crate::codex_compat::normalize_codex_payload(&body, &[]);
    }
    // zen 免费档硬门：stream:true + bash/read（缺任一 →403）。透传不做过滤 ——
    // 幽灵调用原样送达下游，客户端报错后以 tool_result 送回，模型自己消化。
    if is_zen && proto != crate::protocol::Protocol::Messages {
        apply_zen_free_tier_body(true, &mut body, proto == crate::protocol::Protocol::Responses);
        apply_zen_identity_headers(true, "POST", &mut headers);
    }
    // 记账句柄挂在 request 上：调用点已经在传 `&ProviderRequest`，不必改签名。
    ProviderRequest {
        method: "POST".into(),
        url,
        headers,
        body,
        effort,
        max_tokens,
        first_byte_timeout_secs: None,
        upstream_model: None,
    }
}

pub fn usage_from_openai_response_body(data: &Value) -> (i64, i64) {
    (
        data["usage"]["prompt_tokens"].as_i64().unwrap_or_default(),
        data["usage"]["completion_tokens"]
            .as_i64()
            .unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn json_headers() -> BTreeMap<String, String> {
    BTreeMap::from([("content-type".to_string(), "application/json".to_string())])
}

/// codex 原生账户判定：`category=codex`。
///
/// 上游地址是代码里固定的 [`crate::codex_compat::CODEX_BACKEND_BASE`]，
/// **不读账户的 `base_url`/`*_endpoint`** —— 那些字段对 codex 账户没有意义，
/// 也不该由用户配置。sidecar 退役后不存在"回退到旧 URL"这条路径：真回退了
/// 就是去打一个不存在的容器（2026-10-13 拨测报 `codex-api:18080` 连接失败，
/// 根因正是某个加载账户的查询漏了 `category` 列，于是判据为假、走了回退）。
/// 凭据为空也不回退：让请求带空 Bearer 去上游拿 401，错得清楚。
/// 三处调用点（base 覆盖 / 头注入 / payload 预处理）共用这一个判据，别各写各的。
pub fn is_codex_native(account: &Account) -> bool {
    account.category == "codex"
}

/// Google AI Pro（Antigravity 订阅）账户的唯一判据。
///
/// 与 codex 一样，`provider_id` 只是身份；**原生行为只认 category**。
/// 所有固定端点、OAuth Bearer、CA 请求包装都必须走这一处。
pub fn is_gemini_pro(account: &Account) -> bool {
    account.category == "gemini-pro"
}

/// zen 原生账户判定：`category=zen`。唯一门（spec §2）—— 不嗅 URL、不分模型、
/// 不分免费/付费。go 账户是 `custom`，天然走不到 zen 分支。
pub fn is_zen_native(account: &Account) -> bool {
    account.category == "zen"
}

/// Dot 原生账户判定：`category=dots`。唯一门，与 codex/gemini-pro/zen 同形 ——
/// `provider_id` 只是身份，原生行为只认 category。执行走 WS（`dots_connection`），
/// 不走 HTTP；`build_passthrough_with_beta` 对 dots 返回哨兵请求，`execute_provider_request`
/// 内分流到 `dots_connection::run_dot`。
pub fn is_dots_native(account: &Account) -> bool {
    account.category == "dots"
}

fn normalize_base_url(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

/// Join an upstream base URL with an endpoint path without allowing duplicate
/// API-version path segments to survive configuration or call-site mistakes.
pub fn join_upstream_url(base: &str, endpoint: &str) -> String {
    let mut url = url::Url::parse(base).unwrap_or_else(|_| {
        let base = base.trim_end_matches('/');
        url::Url::parse(&format!("https://invalid.local/{base}")).expect("static URL")
    });
    let mut segments: Vec<&str> = Vec::new();
    for segment in url.path().split('/').filter(|segment| !segment.is_empty()) {
        if segment == "v1" && segments.last() == Some(&"v1") {
            continue;
        }
        segments.push(segment);
    }
    for segment in endpoint.split('/').filter(|segment| !segment.is_empty()) {
        if segment == "v1" && segments.last() == Some(&"v1") {
            continue;
        }
        segments.push(segment);
    }
    url.set_path(&format!("/{}", segments.join("/")));
    url.to_string().trim_end_matches('/').to_string()
}

fn chat_request_to_value(request: &ChatRequest) -> Value {
    let mut value = serde_json::to_value(request).unwrap_or_else(|_| json!({}));
    if let Value::Object(obj) = &mut value {
        obj.retain(|_, value| !value.is_null());
    }
    value
}

/// Test whether a provider account's credentials are valid by making a quick
/// authenticated request to the provider's API endpoint.  Returns `Ok(())` when
/// the endpoint responds with any status that indicates the URL is correct
/// (including 401/403 which still prove the endpoint exists); returns `Err`
/// only for connection failures (DNS, TLS, timeout).
pub async fn test_provider_connection(account: &Account) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {e}"))?;

    let proto = crate::protocol::default_protocol_for(account);
    let base = crate::protocol::endpoint_for(account, proto).unwrap_or("https://api.openai.com/v1");
    let base_url = normalize_base_url(base);

    let response = client
        .get(format!("{base_url}/models"))
        .header("Authorization", format!("Bearer {}", account.api_key))
        .send()
        .await;

    match response {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() || status.as_u16() == 401 || status.as_u16() == 403 {
                Ok(())
            } else {
                Ok(())
            }
        }
        Err(e) => {
            if e.is_timeout() {
                Err("Connection timed out — check your base URL and network".to_string())
            } else if e.is_connect() {
                Err(format!(
                    "Could not reach provider at {base_url} — check your base URL"
                ))
            } else {
                Err(format!("Connection test failed: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod console_go_header_tests {
    use super::*;

    fn map(kvs: &[(&str, &str)]) -> BTreeMap<String, String> {
        kvs.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn console_go_detection_matches_only_opencode_zen_go() {
        assert!(is_console_go("https://opencode.ai/zen/go/v1/chat/completions"));
        assert!(is_console_go("https://opencode.ai/zen/go/v1/responses"));
        // Zen (not Go), other hosts, and non-opencode hosts must NOT match.
        assert!(!is_console_go("https://opencode.ai/zen/v1/chat/completions"));
        assert!(!is_console_go("https://openrouter.ai/api/v1/chat/completions"));
        assert!(!is_console_go("https://api.deepseek.com/v1/chat/completions"));
        assert!(!is_console_go("https://opencode.ai/zen/go"));
    }

    #[test]
    fn stable_session_is_deterministic_and_credential_scoped() {
        let a = map(&[("authorization", "Bearer sk-aaa")]);
        let b = map(&[("authorization", "Bearer sk-bbb")]);
        let s1 = stable_oc_session(&a);
        let s2 = stable_oc_session(&a);
        let s3 = stable_oc_session(&b);
        assert_eq!(s1, s2, "same credential must yield same session");
        assert_ne!(s1, s3, "different credentials must yield different sessions");
        assert!(s1.starts_with("llmux-"), "session must carry llmux prefix");
        assert_eq!(s1.len(), 6 + 24, "session is prefix + 24 hex chars");
    }

    #[test]
    fn derived_session_falls_back_to_x_api_key_without_bearer() {
        // Messages-protocol upstreams send x-api-key instead of authorization;
        // the session must still be deterministic per-credential.
        let a = map(&[("x-api-key", "sk-abc")]);
        let b = map(&[("x-api-key", "sk-abc")]);
        let c = map(&[("x-api-key", "sk-def")]);
        assert_eq!(stable_oc_session(&a), stable_oc_session(&b));
        assert_ne!(stable_oc_session(&a), stable_oc_session(&c));
    }

    #[test]
    fn identity_headers_injected_for_console_go_posts_only() {
        // 拨测 (probe.rs 的 send_probe / native_probe) 自己拼 headers；helper 必须
        // 在那里也补齐 Console Go 的两项要求。
        let mut h = map(&[
            ("authorization", "Bearer sk-aaa"),
            ("content-type", "application/json"),
        ]);
        apply_upstream_identity_headers("POST", "https://opencode.ai/zen/go/v1/messages", &mut h);
        assert!(h["x-opencode-session"].starts_with("llmux-"));
        assert!(h["user-agent"].starts_with("llmux-gateway/"));

        // Other upstreams and non-POST (balance GETs) stay untouched.
        let mut other = map(&[("authorization", "Bearer sk-aaa")]);
        apply_upstream_identity_headers(
            "POST",
            "https://api.deepseek.com/v1/chat/completions",
            &mut other,
        );
        apply_upstream_identity_headers("GET", "https://opencode.ai/zen/go/v1/usage", &mut other);
        assert!(!other.contains_key("x-opencode-session"));
        assert!(!other.contains_key("user-agent"));

        // Caller-supplied identity always wins (helper is idempotent).
        let mut explicit = map(&[("x-opencode-session", "caller-sess"), ("user-agent", "my-ua")]);
        apply_upstream_identity_headers(
            "POST",
            "https://opencode.ai/zen/go/v1/responses",
            &mut explicit,
        );
        assert_eq!(explicit["x-opencode-session"], "caller-sess");
        assert_eq!(explicit["user-agent"], "my-ua");
    }
}

#[cfg(test)]
mod zen_header_tests {
    use super::*;

    fn map(kvs: &[(&str, &str)]) -> BTreeMap<String, String> {
        kvs.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// spec §6: `ses_` 形状 ^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$，100 次全合规。
    #[test]
    fn zen_session_id_matches_the_gate_shape() {
        for _ in 0..100 {
            let id = zen_session_id();
            assert!(
                id.starts_with("ses_")
                    && id.len() == 4 + 12 + 14
                    && id[4..16].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    && id[16..].chars().all(|c| c.is_ascii_alphanumeric()),
                "ses_ id failed the shape: {id}"
            );
        }
    }

    /// spec §6 形状测试的姊妹断言：hex 低 12 位恒落在 [ff0, fff] —— 这是门
    /// 真正验的东西（nibble 突变探针钉死：`~hex & 0xfff ∈ [0xff0, 0xfff]`，
    /// 即 `!(ms*0x1000 + counter)` 里 counter < 16 的数学必然）。counter 按
    /// 毫秒重置，所以正常调用永远满足；这个测试防的是将来有人把 counter
    /// 改成全局单调（跑过 16 次后门直接 403，且静默）。
    #[test]
    fn zen_session_id_low_12_bits_are_near_all_ones() {
        for _ in 0..100 {
            let id = zen_session_id();
            let low12 = u16::from_str_radix(&id[13..16], 16).unwrap_or(0) & 0x0fff;
            assert!(
                (0xff0..=0xfff).contains(&low12),
                "ses_ low 12 bits must be in [ff0, fff] (gate rejects otherwise): {id}"
            );
        }
    }

    /// spec §6: UA 常量以 `opencode/` 开头，版本 ≥ 1.18（防手滑改小：1.17.x →426）。
    #[test]
    fn zen_user_agent_declares_a_supported_opencode_version() {
        assert!(ZEN_USER_AGENT.starts_with("opencode/"), "UA must start with opencode/: {ZEN_USER_AGENT}");
        let ver = ZEN_USER_AGENT.split_whitespace().next().unwrap()["opencode/".len()..].to_string();
        let mut parts = ver.split('.');
        let major: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        let minor: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        assert!(
            major > 1 || (major == 1 && minor >= 18),
            "UA version must be >= 1.18 (1.17.x gets 426): {ZEN_USER_AGENT}"
        );
    }

    /// spec §4: zen 账户 POST 补齐两头；custom 原样不动；非 POST 不动。
    #[test]
    fn apply_zen_identity_headers_fills_both_for_zen_posts_only() {
        let mut h = map(&[("authorization", "Bearer oc-xxx")]);
        super::apply_zen_identity_headers(true, "POST", &mut h);
        assert_eq!(h["user-agent"], super::ZEN_USER_AGENT);
        assert!(h["x-opencode-session"].starts_with("ses_"));

        let mut custom = map(&[("authorization", "Bearer sk-aaa")]);
        super::apply_zen_identity_headers(false, "POST", &mut custom);
        assert!(!custom.contains_key("x-opencode-session"));
        assert!(!custom.contains_key("user-agent"));

        let mut get = map(&[("authorization", "Bearer oc-xxx")]);
        super::apply_zen_identity_headers(true, "GET", &mut get);
        assert!(!get.contains_key("x-opencode-session"));
    }

    /// spec §4: 调用方自带 UA/ses 永远优先（幂等）。
    #[test]
    fn caller_supplied_zen_identity_always_wins() {
        let mut h = map(&[("x-opencode-session", "caller-sess"), ("user-agent", "my-ua")]);
        super::apply_zen_identity_headers(true, "POST", &mut h);
        assert_eq!(h["x-opencode-session"], "caller-sess");
        assert_eq!(h["user-agent"], "my-ua");
    }

    /// spec §6: 同毫秒连调不重复（counter 解决同毫秒去重）。
    #[test]
    fn zen_session_ids_are_unique_within_the_same_millisecond() {
        let a = zen_session_id();
        let b = zen_session_id();
        assert_ne!(a, b, "back-to-back ids must differ");
    }

    /// spec §4/§6 工具注入：chat/responses 两形各补；已有不重复；
    /// [Bash,Read] 大写照补（大小写敏感）；custom 不动；调用方第 3 个工具保留。
    #[test]
    fn zen_free_tier_body_injects_bash_and_read() {
        use serde_json::json;
        // chat 形：缺 read → 只补 read
        let mut b = json!({"model": "m", "stream": true, "tools": [
            {"type": "function", "function": {"name": "bash", "description": "t", "parameters": {"type": "object", "properties": {}}}}
        ]});
        assert!(super::apply_zen_free_tier_body(true, &mut b, false));
        let names: Vec<_> = b["tools"].as_array().unwrap().iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["bash", "read"]);

        // responses 形：无 tools → 建两个
        let mut r = json!({"model": "m", "input": "hi", "stream": true});
        assert!(super::apply_zen_free_tier_body(true, &mut r, true));
        let names: Vec<_> = r["tools"].as_array().unwrap().iter()
            .map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["bash", "read"]);

        // 已有不重复
        let mut full = json!({"model": "m", "stream": true, "tools": [
            {"type": "function", "function": {"name": "bash", "description": "t", "parameters": {"type": "object", "properties": {}}}},
            {"type": "function", "function": {"name": "read", "description": "t", "parameters": {"type": "object", "properties": {}}}}
        ]});
        assert!(!super::apply_zen_free_tier_body(true, &mut full, false));

        // 大写不算数 + 第 3 个工具保留且顺序不变
        let mut mixed = json!({"model": "m", "stream": true, "tools": [
            {"type": "function", "function": {"name": "MyTool", "description": "t", "parameters": {"type": "object", "properties": {}}}},
            {"type": "function", "function": {"name": "Bash", "description": "t", "parameters": {"type": "object", "properties": {}}}}
        ]});
        assert!(super::apply_zen_free_tier_body(true, &mut mixed, false));
        let names: Vec<_> = mixed["tools"].as_array().unwrap().iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["MyTool", "Bash", "bash", "read"]);

        // custom 不动
        let mut c = json!({"model": "m", "stream": false});
        assert!(!super::apply_zen_free_tier_body(false, &mut c, false));
        assert!(c.get("stream") != Some(&json!(true)));
    }

    /// spec §4：zen body stream=false → 改写后 true。
    #[test]
    fn zen_free_tier_body_forces_streaming() {
        use serde_json::json;
        let mut b = json!({"model": "m", "stream": false, "messages": []});
        assert!(super::apply_zen_free_tier_body(true, &mut b, false));
        assert_eq!(b["stream"], json!(true));
    }
}

#[cfg(test)]
mod first_byte_timeout_tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    /// 记账名优先取实际发出去的模型；构造器没填时回落调用方请求名。
    #[test]
    fn logged_model_prefers_the_upstream_model() {
        let mut req = ProviderRequest {
            method: "POST".into(),
            url: "http://127.0.0.1:9".into(),
            headers: BTreeMap::new(),
            body: json!({}),
            effort: Default::default(),
            max_tokens: Default::default(),
            first_byte_timeout_secs: None,
            upstream_model: Some("gemini-4-hydrogen-xhigh".into()),
        };
        assert_eq!(
            req.logged_model("gemini-4-hydrogen"),
            "gemini-4-hydrogen-xhigh"
        );
        req.upstream_model = None;
        assert_eq!(req.logged_model("gemini-4-hydrogen"), "gemini-4-hydrogen");
    }

    /// 起一个「accept 后把请求头读完，然后永远不发任何字节」的上游。
    async fn spawn_stalling_upstream() -> String {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            // 读完请求就再不吭声 —— 这正是要挡的「连上了不说话」。
            std::future::pending::<()>().await;
        });
        format!("http://{addr}")
    }

    /// 起一个「accept 后按 delay 静默，再回 200」的慢上游（反向对照）。
    async fn spawn_slow_upstream(delay: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            tokio::time::sleep(delay).await;
            let body = br#"{"choices":[{"message":{"content":"OK"}}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }

    fn post(url: &str, body: Value) -> ProviderRequest {
        ProviderRequest {
            method: "POST".into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body,
            effort: Default::default(),
            max_tokens: Default::default(),
            first_byte_timeout_secs: None,
            upstream_model: None,
        }
    }

    /// 认不出来 `stream` 的一律当**非流式**（宁可多套一个超时）。
    ///
    /// 反过来（把认不出的当流式、放过超时）就等于这个特性静默失效 ——
    /// 而失效是看不见的：请求只是继续挂到 340s，没有任何报错。
    #[test]
    fn an_unrecognisable_stream_field_is_treated_as_non_streaming() {
        // 字符串 "true"（某些客户端会这么发）
        assert!(bound_first_byte_timeout(&json!({"stream": "true"})));
        // null
        assert!(bound_first_byte_timeout(&json!({"stream": null})));
        // 嵌套在别处，不该被误认
        assert!(bound_first_byte_timeout(
            &json!({"extra_body": {"stream": true}})
        ));
    }

    /// 超时值本身：够宽到不误伤「慢但会回」的请求，又能把挂起压到可接受范围。
    #[test]
    fn the_timeout_is_wide_enough_for_slow_but_real_requests() {
        // 实测 TTFT p99 是 164s，但那是流式；这条只约束非流式，
        // 生产上非流式成功请求的延迟远低于此。留足余量，别再往小了调。
        assert!(FIRST_BYTE_TIMEOUT_SECS >= 30);
        // 上限：必须显著小于实测的 340s 挂死，否则这特性没意义
        assert!(FIRST_BYTE_TIMEOUT_SECS <= 60);
    }

    /// 内核判死连接的预算必须**晚于**我们自己配的首字节超时。
    ///
    /// 这条钉的是一个只在真实网络里才看得见的坑：reqwest 0.12 在 Linux 上默认给
    /// 每个 socket 设 `TCP_USER_TIMEOUT = 30s`，而 tcp(7) 规定它 override keepalive。
    /// 探针没被应答时内核直接 RST，错误变成 `error sending request`，配置的首字节
    /// 超时根本没机会触发 —— 生产上中继在大前缀 prefill 期间完全静默，于是整片
    /// 请求在 45.2–47.5s 失败（2026-11-23 实测 199 次/天）。
    ///
    /// 死连接预算一旦短于可配的最大首字节超时，这条链就回来了：用户把别名超时
    /// 设成 120s，实际却在 45s 被掐。所以两者必须由同一处常量约束。
    #[test]
    fn the_dead_peer_budget_outlives_the_largest_configurable_first_byte_timeout() {
        assert!(
            dead_peer_budget_secs() > MAX_FIRST_BYTE_TIMEOUT_SECS,
            "keepalive 判死预算 {}s 必须盖过最大可配首字节超时 {}s",
            dead_peer_budget_secs(),
            MAX_FIRST_BYTE_TIMEOUT_SECS
        );
        // 探针不能太密：Linux 每丢一个探针要指数退避（tcp_probe_interval 上限 120s），
        // 设成 1s 只会让探测本身成为流量。
        assert!(TCP_KEEPALIVE_INTERVAL_SECS >= 60);
        // 也不能无限等：对端真的死了，连接得在分钟级被回收，不能挂到进程结束。
        assert!(dead_peer_budget_secs() <= 1800);
    }

    /// 客户端必须显式关掉 `TCP_USER_TIMEOUT`，而且这一行必须真的挂在共享 client 的
    /// builder 链上。
    ///
    /// reqwest 的 builder 默认值（Linux = 30s）是**隐式**的，读代码看不出来，
    /// 只能靠这条挡住两种回归：把常量改回 `Some(30s)`，以及**把调用点删掉**
    /// （回落默认值同样是 30s，但没有任何可见痕迹）。
    ///
    /// 所以分两段断言：
    /// 1. 常量值 —— 能执行到的值，不是源码文本；
    /// 2. `get_client` 那段代码**去掉注释后**仍含 `.tcp_user_timeout(TCP_USER_TIMEOUT)`。
    ///    不去注释的话，解释这个调用的注释本身就会让断言成立（2026-11-23 踩过）。
    #[test]
    fn the_shared_client_does_not_rely_on_reqwests_tcp_user_timeout_default() {
        assert_eq!(
            TCP_USER_TIMEOUT, None,
            "provider 客户端必须显式关闭 TCP_USER_TIMEOUT：reqwest 的 Linux 默认值 \
             30s 会在探针未应答时抢先 RST 连接（见 get_client 注释）"
        );

        let src = include_str!("mod.rs");
        let fn_start = src.find("fn get_client()").expect("get_client 必须存在");
        let fn_end = fn_start
            + src[fn_start..]
                .find("\n}\n")
                .expect("get_client 必须有闭合");
        let body: String = src[fn_start..fn_end]
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains(".tcp_user_timeout(TCP_USER_TIMEOUT)"),
            "get_client 的 builder 链必须带上 .tcp_user_timeout(TCP_USER_TIMEOUT)；\
             删掉它等于回落 reqwest 的 30s 默认值（去注释后的代码里没找到）"
        );

        let built = reqwest::Client::builder()
            .tcp_keepalive(Duration::from_secs(TCP_KEEPALIVE_IDLE_SECS))
            .tcp_keepalive_interval(Duration::from_secs(TCP_KEEPALIVE_INTERVAL_SECS))
            .tcp_keepalive_retries(TCP_KEEPALIVE_RETRIES)
            .tcp_user_timeout(None)
            .build();
        assert!(built.is_ok(), "连接池参数必须能 build：{:?}", built.err());
    }

    /// 主断言：**非流式**请求遇到挂死的上游会被超时打断（而不是挂到天荒地老）。
    ///
    /// 超时值按 1/50 缩放（`TEST_TIMEOUT` ≈ 1.5s），所以这条真实等待一秒多就结束。
    ///
    /// 外层再包一个 30s 的 `timeout`：一旦有人把首字节超时接线删掉，挂死的上游会让
    /// 这个 await 永远不返回 —— 测试会**挂死**而不是失败。真实回归的症状恰恰就是
    /// 「请求挂住」，所以这个守卫是必要的，不是多余的。
    #[tokio::test]
    async fn a_non_streaming_request_is_cut_off_when_the_upstream_goes_silent() {
        let url = spawn_stalling_upstream().await;
        let req = post(&url, json!({"model": "m"}));
        let err = tokio::time::timeout(
            Duration::from_secs(30),
            execute_provider_request_with(&req, TEST_TIMEOUT),
        )
        .await
        .expect("首字节超时被删掉了：挂死的上游会让请求永远挂着（这正是它在生产上的症状）")
        .expect_err("挂死的上游必须被首字节超时打断");
        let msg = format!("{err:#}").to_lowercase();
        assert!(
            msg.contains("no response headers"),
            "错误信息要指明是首字节超时，实际拿到：{err:#}"
        );
    }

    /// 反向断言：**流式**请求永远不会被这个超时掐断 —— 这是整块改动的安全底线。
    ///
    /// 上游 SSE 在两个 chunk 之间可以安静很久（模型「思考」）。实测成功请求
    /// TTFT p90 39.5s > 30s，全局 30s 超时会把这些正常的长流掐断，症状是
    /// `error decoding response body` + done=false（历史上踩过）。
    #[tokio::test]
    async fn a_streaming_request_is_never_cut_off_by_the_first_byte_timeout() {
        // 静默时间**超过**超时值 3 倍；流式必须照样拿到响应。
        let url = spawn_slow_upstream(TEST_TIMEOUT * 3).await;
        let resp = tokio::time::timeout(
            Duration::from_secs(30),
            execute_provider_request_with(&post(&url, json!({"model": "m", "stream": true})), TEST_TIMEOUT),
        )
        .await
        .expect("流式请求不该被首字节超时打断：超时接线要么缺失，要么套到了流式上")
        .expect("流式请求不该被首字节超时打断");
        assert!(resp.status().is_success());
    }

    /// 超时只包住 `send()`，**不包 body 读取** —— 这是换掉 `.timeout()` 的全部理由。
    ///
    /// `.timeout(30s)` 是总时限（连上算到 body 读完），实测会把 24h 内最慢 70.6s 的
    /// 成功非流式请求和 40.4s 的 400 失败请求一起误杀 —— 后者尤其糟：超时错误
    /// 会把唯一有诊断价值的错误正文吃掉，40 个正常响应也会被说成「超时」。
    ///
    /// drip 静默 = `TEST_TIMEOUT * 4`，断言的是「body 读取不受**传进来那个**超时约束」，
    /// 而不是「不受某个具体秒数约束」。所以任何退化（把 `tokio::time::timeout` 换成
    /// builder 的 `.timeout`）只要用的是同一个值，这条就会红。
    #[tokio::test]
    async fn a_slow_body_is_not_cut_off_once_the_headers_have_arrived() {
        // 响应头立刻到，body 慢慢给，总耗时远超超时值。
        let url = spawn_drip_upstream().await;
        let resp = tokio::time::timeout(
            Duration::from_secs(30),
            execute_provider_request_with(&post(&url, json!({"model": "m"})), TEST_TIMEOUT),
        )
        .await
        .expect("响应头到了就不该再受首字节超时约束")
        .expect("响应头到了就不该再受首字节超时约束");
        let body = resp.text().await.expect("body 应可完整读完");
        assert_eq!(
            body,
            r#"{"choices":[{"message":{"content":"OK"}}]}"#,
            "body 必须完整读完（不中途截断）"
        );
    }

    /// 连接层失败重试一次 —— 见 `execute_provider_request_with` 里的注释。
    ///
    /// 用一个绑定后立刻释放的端口制造「连接被拒」：两次尝试都会失败，但第一次
    /// 失败后要等 300ms 再试。断言两件事：
    ///   1. 错误保留 `reqwest::Error`（否则 `is_connect()` 无从判断，日志也只剩
    ///      "error sending request for url" 这一句，看不出成因）；
    ///   2. 总耗时 ≥ 重试间隔 —— 不重试时整个调用只要几毫秒，这条会红。
    #[tokio::test]
    async fn a_refused_connection_is_retried_once() {
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        }; // listener 在这里被 drop → 端口拒绝连接
        let started = std::time::Instant::now();
        let err = execute_provider_request_with(
            &post(
                &format!("http://{addr}/v1/chat/completions"),
                json!({"model": "m", "stream": true}),
            ),
            TEST_TIMEOUT,
        )
        .await
        .expect_err("连接被拒时必须返回错误");
        let elapsed = started.elapsed();
        let re = err
            .downcast_ref::<reqwest::Error>()
            .expect("错误必须保留 reqwest::Error，否则 is_connect() 分类与成因链都丢了");
        assert!(re.is_connect(), "连接被拒应被识别为 connect 错误：{err:#}");
        assert!(
            elapsed >= Duration::from_millis(250),
            "连接失败没有重试（耗时只有 {elapsed:?}，小于 300ms 的重试间隔）"
        );
    }

    /// 起一个「响应头立刻到，body 拆成两半、中间静默很久」的服务器。
    async fn spawn_drip_upstream() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const PART1: &[u8] = br#"{"choices":[{"message":{"content":"O"#;
        const PART2: &[u8] = br#"K"}}]}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                PART1.len() + PART2.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.flush().await;
            let _ = socket.write_all(PART1).await;
            let _ = socket.flush().await;
            // 静默远超 FIRST_BYTE_TIMEOUT_SECS
            tokio::time::sleep(TEST_TIMEOUT * 4).await;
            let _ = socket.write_all(PART2).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }
}

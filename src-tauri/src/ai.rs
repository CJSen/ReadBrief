//! AI 调用下沉 Rust(P0-2):WebView 不再直连任何 AI 域名,密钥永不进入渲染进程。
//!
//! 架构:
//! - `ai_stream` 命令:接收服务配置 + 请求体,在 Rust 侧序列化三协议(openai/claude/gemini)、
//!   reqwest 发流式请求、解析 SSE,经 `ai-delta` / `ai-error` / `ai-done` 事件回传前端
//! - 统一超时(60s)、输入长度截断(20k 字符)、protocol 白名单
//! - Gemini Key 从 URL query 移到 `x-goog-api-key` 请求头(不再落 URL/日志)
//!
//! 前端对应实现: `src/lib/ai/provider.ts` 的 `streamChat` 改为 invoke 本命令 + 监听事件。

use crate::error::{AppError, AppResult};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tauri::Emitter;

/// AI 服务配置(由前端传入,apiKey 仅在本进程内使用,不回传)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiServiceConfig {
    pub protocol: String,
    pub api_key: String,
    pub base_url: Option<String>,
    pub model: String,
    /// 用户自定义附加参数(JSON 对象文本),深合并进请求体。
    /// 用途:关闭思考(`reasoning_effort` / `enable_thinking` / `thinking.type` 等厂商私有参数)。
    #[serde(default)]
    pub extra_params: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiRequest {
    pub system: Option<String>,
    pub user: String,
    pub stream: bool,
    pub max_tokens: u32,
    pub model: Option<String>,
    /// 快捷键级附加参数(非空时深合并覆盖服务级 extra_params;为空则沿用服务级)
    #[serde(default)]
    pub extra_params_override: Option<String>,
}

/// 事件回传载荷(delta/error/done 共用)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AiEvent {
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    done: Option<bool>,
}

/// 请求超时:60s(此前前端 fetch 无超时兜底,服务端长时间无响应会永久转圈)
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// 全进程共用一个 HTTP 客户端。
///
/// 每次请求都 `Client::builder().build()` 会丢掉连接池,日志里每次都是
/// `starting new connection` —— 每个请求都要重新 TCP 握手(走系统代理时还要多一跳)。
/// 复用后同一 host 的连接可保持存活,流式请求的首字延迟少一次 RTT。
fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|e| {
                log::warn!("HTTP 客户端构建失败,回退默认配置: {e}");
                reqwest::Client::new()
            })
    })
}

/// 划词总结/翻译快捷键在 deepseek 服务下的默认附加参数(关闭思考)。
/// 无注释的纯净 JSON:此值直接进入请求体,注释版仅用于设置页展示。
pub const DEEPSEEK_DISABLE_THINKING: &str = r#"{ "thinking": { "type": "disabled" } }"#;
/// 输入长度上限:20k 字符(此前前端直发全文无截断,可被超大文本撑爆)
const MAX_INPUT_CHARS: usize = 20_000;

/// 校验 protocol 是否为支持枚举之一(防剪贴板导入非法值后浮窗崩溃)
fn validate_protocol(p: &str) -> Result<(), AppError> {
    match p {
        "openai" | "claude" | "gemini" | "deepseek" => Ok(()),
        other => Err(AppError::Invalid(format!("未知协议: {other}"))),
    }
}

/// 截断超长文本(保留头部,避免超大输入)
fn truncate_input(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(MAX_INPUT_CHARS).collect();
    if chars.next().is_some() {
        // 有被截断的内容,追加提示
        head
    } else {
        head
    }
}

/// 由系统控制、不允许 extra_params 覆盖的字段(各协议命名不同,故两类都列)。
/// 这些字段一旦被改必然导致请求失败或行为异常,且均已由 UI 其它控件控制。
const RESERVED_KEYS: [&str; 7] = [
    "model",
    "messages",
    "contents",
    "stream",
    "max_tokens",
    "maxOutputTokens",
    "system",
];

/// 深合并:overlay 的同名键覆盖 base,双方均为对象时继续下沉。
/// 必须深合并而非浅覆盖 —— gemini 的 `generationConfig` 已含 `maxOutputTokens`,
/// 浅覆盖会把整个对象吃掉,导致输出上限丢失、长总结被截断。
fn merge_json(base: &mut serde_json::Value, overlay: serde_json::Value) {
    let (Some(base_obj), Some(overlay_obj)) = (base.as_object_mut(), overlay.as_object()) else {
        return;
    };
    for (k, v) in overlay_obj {
        // 先判定再取可变引用:避免 match guard 持有 borrow 导致 insert 冲突
        let nested = base_obj
            .get(k)
            .map(|b| b.is_object() && v.is_object())
            .unwrap_or(false);
        if nested {
            if let Some(b) = base_obj.get_mut(k) {
                merge_json(b, v.clone());
            }
        } else {
            // 数组与标量不合并,直接覆盖
            base_obj.insert(k.clone(), v.clone());
        }
    }
}

/// 剥离 JSON 中的注释(`//` 行注释与 `/* */` 块注释),字符串内部的 `//` 不受影响。
/// extra_params 面向人手阅读,允许带注释;但上游 API 不接受,发送前必须剥掉。
fn strip_json_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                // 跳过被转义的下一字符,避免 \" 误判为字符串结束
                if let Some(&n) = chars.peek() {
                    out.push(n);
                    chars.next();
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' => match chars.peek() {
                // 行注释:丢弃到换行(保留换行,维持行号以便定位错误)
                Some('/') => {
                    while let Some(n) = chars.next() {
                        if n == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                        if n == '\n' {
                            out.push('\n');
                        }
                    }
                }
                _ => out.push('/'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// 把 extra_params 解析为待合并对象。
/// 任何异常(空 / 非法 JSON / 非对象)都只告警并跳过 —— **可用性优先**:
/// 绝不因为附加参数有问题而让划词总结失败,退化为「无附加参数」继续请求。
fn parse_extra_params(raw: Option<&str>) -> Option<serde_json::Value> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    // 预填值带 // 注释(便于用户理解每个键),发送前剥离;行为须与前端
    // paramsOverride.ts::stripJsonComments 一致,否则出现「前端通过、后端跳过」的分歧
    let text = strip_json_comments(raw).trim().to_string();
    if text.is_empty() {
        return None;
    }
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("extra_params 非法 JSON,已跳过: {e}");
            return None;
        }
    };
    let Some(obj) = value.as_object() else {
        log::warn!("extra_params 必须是 JSON 对象,已跳过");
        return None;
    };
    let reserved: Vec<&str> = obj
        .keys()
        .filter(|k| RESERVED_KEYS.contains(&k.as_str()))
        .map(|k| k.as_str())
        .collect();
    if !reserved.is_empty() {
        log::warn!("extra_params 含系统保留字段,已忽略: {reserved:?}");
    }
    let filtered: serde_json::Map<String, serde_json::Value> = obj
        .iter()
        .filter(|(k, _)| !RESERVED_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if filtered.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(filtered))
    }
}

/// DEBUG 级别记录完整请求(URL/headers/body),供排查参数覆盖与上游报错。
/// 鉴权头值脱敏:仅保留前 8 字符 + 长度,API Key 不落盘(与「日志不落密钥」约定一致)。
fn log_request_debug(id: &str, url: &str, headers: &[(String, String)], body: &serde_json::Value) {
    let masked: Vec<String> = headers
        .iter()
        .map(|(k, v)| {
            let kl = k.to_lowercase();
            if kl == "authorization" || kl == "x-api-key" || kl == "x-goog-api-key" {
                let head: String = v.chars().take(8).collect();
                format!("{k}: {head}…(len={})", v.len())
            } else {
                format!("{k}: {v}")
            }
        })
        .collect();
    log::debug!(
        "AI 请求详情: id={id}\nURL: {url}\nHeaders: {}\nBody: {}",
        masked.join("; "),
        serde_json::to_string_pretty(body).unwrap_or_else(|_| "<序列化失败>".into()),
    );
}

/// 构造请求 URL / headers / body(三协议序列化,Rust 侧实现)
fn build_request(
    req: &AiRequest,
    config: &AiServiceConfig,
) -> Result<(String, Vec<(String, String)>, serde_json::Value), AppError> {
    validate_protocol(&config.protocol)?;
    let base = config
        .base_url
        .as_deref()
        .unwrap_or(match config.protocol.as_str() {
            "claude" => "https://api.anthropic.com",
            "gemini" => "https://generativelanguage.googleapis.com",
            "deepseek" => "https://api.deepseek.com",
            _ => "https://api.openai.com/v1",
        })
        .trim_end_matches('/');

    let model = req.model.as_deref().unwrap_or(&config.model);

    let (url, headers, mut body) = match config.protocol.as_str() {
        // DeepSeek 官方为 OpenAI 兼容协议:同一套请求/SSE 解析
        "openai" | "deepseek" => {
            let mut messages = Vec::new();
            if let Some(sys) = &req.system {
                messages.push(serde_json::json!({ "role": "system", "content": sys }));
            }
            messages.push(serde_json::json!({ "role": "user", "content": req.user }));
            (
                format!("{base}/chat/completions"),
                vec![
                    ("Authorization".into(), format!("Bearer {}", config.api_key)),
                    ("Content-Type".into(), "application/json".into()),
                ],
                serde_json::json!({
                    "model": model,
                    "messages": messages,
                    "stream": req.stream,
                    "max_tokens": req.max_tokens,
                }),
            )
        }
        "claude" => {
            let mut messages = Vec::new();
            messages.push(serde_json::json!({ "role": "user", "content": req.user }));
            (
                format!("{base}/v1/messages"),
                vec![
                    ("x-api-key".into(), config.api_key.clone()),
                    ("anthropic-version".into(), "2023-06-01".into()),
                    ("Content-Type".into(), "application/json".into()),
                ],
                serde_json::json!({
                    "model": model,
                    "max_tokens": req.max_tokens,
                    "system": req.system,
                    "messages": messages,
                    "stream": req.stream,
                }),
            )
        }
        "gemini" => {
            let contents: Vec<serde_json::Value> = {
                let mut list = Vec::new();
                if let Some(sys) = &req.system {
                    list.push(serde_json::json!({ "role": "user", "parts": [{ "text": sys }] }));
                }
                list.push(serde_json::json!({ "role": "user", "parts": [{ "text": req.user }] }));
                list
            };
            (
                format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse"),
                vec![
                    // Gemini Key 用请求头,不再拼 URL query(防 URL 泄露到日志/网络层)
                    ("x-goog-api-key".into(), config.api_key.clone()),
                    ("Content-Type".into(), "application/json".into()),
                ],
                serde_json::json!({
                    "contents": contents,
                    "generationConfig": { "maxOutputTokens": req.max_tokens },
                }),
            )
        }
        _ => unreachable!("protocol 已校验"),
    };

    // 附加用户自定义参数(深合并;非法/含保留字段已在 parse_extra_params 内剔除并告警)。
    // 两层合并:快捷键级(override)非空 → 深合并覆盖服务级;为空 → 沿用服务级。
    let mut extra = parse_extra_params(config.extra_params.as_deref());
    if let Some(overlay) = parse_extra_params(req.extra_params_override.as_deref()) {
        match extra.as_mut() {
            Some(base) if base.is_object() => merge_json(base, overlay),
            _ => extra = Some(overlay),
        }
    }
    if let Some(extra) = extra {
        merge_json(&mut body, extra);
    }
    Ok((url, headers, body))
}

/// 发送 ai-error 事件(AppError → 前端可识别的 {type, message} 结构)
fn emit_error(app: &tauri::AppHandle, request_id: &str, err: &AppError) {
    let (err_type, message) = match err {
        AppError::Auth(m) => ("auth", m.clone()),
        AppError::RateLimit(m) => ("rate_limit", m.clone()),
        AppError::Network(m) => ("network", m.clone()),
        AppError::Upstream { status, message } => {
            let _ = status;
            ("network", message.clone())
        }
        AppError::Invalid(m) | AppError::Internal(m) => ("unknown", m.clone()),
    };
    let _ = app.emit(
        "ai-error",
        AiEvent {
            request_id: request_id.to_string(),
            text: None,
            error: Some(serde_json::json!({ "type": err_type, "message": message })),
            done: None,
        },
    );
}

/// SSE data 行解析结果:正文增量 + 思考增量 + 结束原因(三协议统一)
struct ExtractedDelta {
    /// 正文增量(content / text_delta / 非 thought part)
    text: String,
    /// 思考增量(reasoning_content / thinking_delta / thought part),空串 = 无思考内容
    reasoning_text: String,
    /// finish_reason(截断检测,openai 系为 "length")
    finish_reason: Option<String>,
}

/// 从 SSE 数据行提取文本 delta(三协议共用)。
/// 思考型模型识别(运行时行为,不看模型名):
/// - openai 兼容:思考在 `delta.reasoning_content`,正文在 `delta.content`
/// - claude:思考为 `content_block_delta` 的 `thinking_delta`(内容在 delta.thinking),正文为 `text_delta`
/// - gemini:思考为 `parts[].thought == true` 的 part,正文为普通 text part
fn extract_delta(protocol: &str, data: &str) -> Result<ExtractedDelta, String> {
    if data == "[DONE]" {
        return Ok(ExtractedDelta {
            text: String::new(),
            reasoning_text: String::new(),
            finish_reason: None,
        });
    }
    let json: serde_json::Value =
        serde_json::from_str(data).map_err(|e| format!("SSE JSON 解析失败: {e}"))?;
    // 协议层错误(如 OpenAI 流中返回 {"error": ...})
    if let Some(err) = json.get("error") {
        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("上游错误");
        return Err(msg.to_string());
    }
    match protocol {
        // DeepSeek 官方为 OpenAI 兼容协议:同样解析 choices[].delta(reasoning_content/content)
        "openai" | "deepseek" => {
            let choice = json.get("choices").and_then(|c| c.get(0));
            let delta = choice.and_then(|c| c.get("delta"));
            let reasoning_text = delta
                .and_then(|d| d.get("reasoning_content"))
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string();
            let text = if reasoning_text.is_empty() {
                delta
                    .and_then(|d| d.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            let finish_reason = choice
                .and_then(|c| c.get("finish_reason"))
                .and_then(|f| f.as_str())
                .map(String::from);
            Ok(ExtractedDelta {
                text,
                reasoning_text,
                finish_reason,
            })
        }
        "claude" => {
            let is_delta = json.get("type").and_then(|t| t.as_str()) == Some("content_block_delta");
            if is_delta {
                let delta_type = json
                    .get("delta")
                    .and_then(|d| d.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let delta = json.get("delta");
                if delta_type == "thinking_delta" {
                    // 思考增量(思考型;仅当请求开启 thinking 或网关默认开启时出现)
                    Ok(ExtractedDelta {
                        text: String::new(),
                        reasoning_text: delta
                            .and_then(|d| d.get("thinking"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string(),
                        finish_reason: None,
                    })
                } else if delta_type == "text_delta" {
                    Ok(ExtractedDelta {
                        text: delta
                            .and_then(|d| d.get("text"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string(),
                        reasoning_text: String::new(),
                        finish_reason: None,
                    })
                } else {
                    Ok(ExtractedDelta {
                        text: String::new(),
                        reasoning_text: String::new(),
                        finish_reason: None,
                    })
                }
            } else {
                Ok(ExtractedDelta {
                    text: String::new(),
                    reasoning_text: String::new(),
                    finish_reason: None,
                })
            }
        }
        "gemini" => {
            let mut out = String::new();
            let mut thinking = String::new();
            if let Some(parts) = json
                .get("candidates")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    // thought:true 的 part 是思考内容,不得混入正文回显
                    let is_thought = part.get("thought").and_then(|t| t.as_bool()).unwrap_or(false);
                    if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                        if is_thought {
                            thinking.push_str(t);
                        } else {
                            out.push_str(t);
                        }
                    }
                }
            }
            Ok(ExtractedDelta {
                text: out,
                reasoning_text: thinking,
                finish_reason: None,
            })
        }
        _ => Ok(ExtractedDelta {
            text: String::new(),
            reasoning_text: String::new(),
            finish_reason: None,
        }),
    }
}

/// 流式 AI 总结:发请求 → 解析 SSE → 事件回传前端。
/// 前端监听 `ai-delta`(增量文本) / `ai-error`(失败) / `ai-done`(成功结束)。
/// `request_id` 由前端生成,用于关联事件(支持并发/连续请求不错配)。
#[tauri::command]
pub async fn ai_stream(
    app: tauri::AppHandle,
    config: AiServiceConfig,
    request: AiRequest,
    request_id: String,
) -> AppResult<()> {
    let started = std::time::Instant::now();
    // 只记元数据(协议/模型/长度),不落任何文本与密钥
    log::info!(
        "AI 请求开始: id={request_id} protocol={} model={} 输入{}字符",
        config.protocol,
        request.model.as_deref().unwrap_or(&config.model),
        request.user.chars().count()
    );
    let user = truncate_input(&request.user);
    let req = AiRequest {
        system: request.system.map(|s| truncate_input(&s)),
        user,
        stream: true,
        max_tokens: request.max_tokens,
        model: request.model,
        extra_params_override: request.extra_params_override,
    };

    let (url, headers, body) = match build_request(&req, &config) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("AI 请求构建失败: id={request_id}: {e}");
            emit_error(&app, &request_id, &e);
            // 错误已随 ai-error 事件回传,invoke 正常 resolve(避免前端双发错误)
            return Ok(());
        }
    };

    let client = http_client();

    let mut header_map = reqwest::header::HeaderMap::new();
    for (k, v) in &headers {
        if let (Ok(kh), Ok(vh)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            header_map.insert(kh, vh);
        }
    }
    log_request_debug(&request_id, &url, &headers, &body);

    let response = match client
        .post(&url)
        .headers(header_map)
        .json(&body)
        .send()
        .await
    {
        Ok(r) => {
            log::debug!("AI 响应就绪: id={request_id} HTTP {}", r.status());
            r
        }
        Err(e) => {
            log::warn!("AI 网络错误: id={request_id}: {e}");
            emit_error(&app, &request_id, &AppError::from(e));
            return Ok(());
        }
    };

    // 非 2xx:读取错误体(截断)回传
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let body_snippet: String = text.chars().take(200).collect();
        let (err_type, message) = match status {
            401 | 403 => ("auth", format!("鉴权失败(HTTP {status})")),
            429 => ("rate_limit", format!("请求受限或额度不足(HTTP {status})")),
            500..=599 | 408 => ("network", format!("服务端异常(HTTP {status})")),
            _ => ("unknown", format!("HTTP {status}: {body_snippet}")),
        };
        log::warn!("AI 上游错误: id={request_id} HTTP {status}");
        let _ = app.emit(
            "ai-error",
            AiEvent { request_id: request_id.clone(), text: None, error: Some(serde_json::json!({ "type": err_type, "message": message })), done: None },
        );
        // 错误已随事件回传
        return Ok(());
    }

    // 流式读取:逐行解析 SSE(处理跨 chunk 拆分)
    // 关键:用字节缓冲(Vec<u8>)而非 String,按 \n 字节切行后整行 UTF-8 解码。
    // 原因:bytes_stream 的 chunk 按 TCP/TLS 传输边界切割,可能落在 UTF-8 多字节
    // 字符中间(中/韩/日 3 字节,法/德/西/阿拉伯等重音字符 2 字节,emoji 4 字节)。
    // 若先 from_utf8_lossy 再按 String 切行,残字节已被替换为 U+FFFD(不可逆)→ 乱码。
    // 字节缓冲 + 行边界解码:SSE 每行内是完整 UTF-8,多字节字符不会被拆,多语言通用。
    let protocol = config.protocol.clone();
    let mut stream = response.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut failed = false;
    // 思考型模型支持(运行时识别,三协议统一):
    // 思考增量 → ai-thinking(text=增量,前端累计并显示「思考中」/完成后可展开查看)
    // finish_reason=length(触及 max_tokens 上限):零正文→报错;有正文→追加「可能不完整」提示
    let mut saw_reasoning = false;
    let mut saw_content = false;
    let mut truncated = false;
    let mut out_chars: usize = 0;

    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                buf.extend_from_slice(&bytes);
                // 按字节 \n 切行:完整行立即处理,最后不完整行保留在 buf(等下次 chunk)
                let processed: Vec<u8> = if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
                    let tail = buf.split_off(pos + 1);
                    let head = std::mem::replace(&mut buf, tail);
                    head
                } else {
                    Vec::new()
                };
                for line_bytes in processed.split(|&b| b == b'\n') {
                    // 字节级跳过空行 / SSE 注释行(: 开头)
                    if line_bytes.is_empty() || line_bytes.first() == Some(&b':') {
                        continue;
                    }
                    if let Some(data_bytes) = line_bytes.strip_prefix(b"data:") {
                        // 整行 UTF-8 解码:行内是完整 UTF-8,跨 chunk 不会拆坏多字节字符。
                        // (多语言通用:中/韩/日 3 字节,法/德/西/阿拉伯等重音字符 2 字节,
                        //  emoji 4 字节,只要完整在一行内即安全。极端行内非法字节仍 lossy 容错。)
                        let data = String::from_utf8_lossy(data_bytes);
                        let data = data.trim();
                        match extract_delta(&protocol, data) {
                            Ok(d) => {
                                if d.finish_reason.as_deref() == Some("length") {
                                    truncated = true;
                                }
                                if !d.reasoning_text.is_empty() {
                                    saw_reasoning = true;
                                    let _ = app.emit(
                                        "ai-thinking",
                                        AiEvent { request_id: request_id.clone(), text: Some(d.reasoning_text), error: None, done: None },
                                    );
                                } else if !d.text.is_empty() {
                                    saw_content = true;
                                    out_chars += d.text.chars().count();
                                    let _ = app.emit(
                                        "ai-delta",
                                        AiEvent { request_id: request_id.clone(), text: Some(d.text), error: None, done: None },
                                    );
                                }
                            }
                            Err(msg) => {
                                failed = true;
                                log::warn!("SSE 解析失败: id={request_id}: {msg}");
                                let _ = app.emit(
                                    "ai-error",
                                    AiEvent { request_id: request_id.clone(), text: None, error: Some(serde_json::json!({ "type": "unknown", "message": msg })), done: None },
                                );
                            }
                        }
                    }
                }
            }
            Err(e) => {
                failed = true;
                log::warn!("流读取中断: id={request_id}: {e}");
                let _ = app.emit(
                    "ai-error",
                    AiEvent { request_id: request_id.clone(), text: None, error: Some(serde_json::json!({ "type": "network", "message": e.to_string() })), done: None },
                );
            }
        }
    }

    // 仅成功路径 emit done —— 失败/中止绝不触发前端落库(P0-3 门控,与前端双保险)
    if !failed {
        log::info!(
            "AI 请求完成: id={request_id} 耗时{}ms 输出{out_chars}字符",
            started.elapsed().as_millis()
        );
        // 思考型模型「只思考未输出」:思考耗尽 max_tokens → 明确提示配额不足,不再静默空结果
        if saw_reasoning && truncated && !saw_content {
            let _ = app.emit(
                "ai-error",
                AiEvent { request_id: request_id.clone(), text: None, error: Some(serde_json::json!({ "type": "unknown", "message": "输出配额不足：思考内容与正文共享 max_tokens 配额，当前被思考耗尽。建议在设置中调大输出上限，或改用非思考型模型" })), done: None },
            );
            return Ok(());
        }
        // 有正文但被 max_tokens 截断(finish_reason=length)→ 追加提示,
        // 让用户知道内容不完整,而非静默 done 误以为总结就这样
        if truncated && saw_content {
            let _ = app.emit(
                "ai-delta",
                AiEvent { request_id: request_id.clone(), text: Some("\n\n（输出已达上限，可能不完整）".into()), error: None, done: None },
            );
        }
        let _ = app.emit(
            "ai-done",
            AiEvent { request_id, text: None, error: None, done: Some(true) },
        );
    }
    Ok(())
}

/// 连接测试(Rust 侧发最小请求,验证连通性与鉴权)
#[tauri::command]
pub async fn ai_test(config: AiServiceConfig) -> AppResult<serde_json::Value> {
    let start = std::time::Instant::now();
    let req = AiRequest {
        system: Some("回复两个字:ok".into()),
        user: "ping".into(),
        stream: false,
        // 思考型模型(reasoner 类)的 max_tokens 含思考,8 太小连一句思考都不够,
        // 会导致 content 恒空、测速结果失真;64 足以完成「验证连通+鉴权」的最小请求
        max_tokens: 64,
        extra_params_override: None,
        model: None,
    };
    let (url, headers, body) = build_request(&req, &config)?;

    let client = http_client();
    let mut header_map = reqwest::header::HeaderMap::new();
    for (k, v) in &headers {
        if let (Ok(kh), Ok(vh)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            header_map.insert(kh, vh);
        }
    }
    log_request_debug("test", &url, &headers, &body);

    let response = client.post(&url).headers(header_map).json(&body).send().await?;
    let elapsed = start.elapsed().as_millis() as u64;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let snippet: String = text.chars().take(200).collect();
        let err_type = match status {
            401 | 403 => "auth",
            429 => "rate_limit",
            500..=599 | 408 => "network",
            _ => "unknown",
        };
        log::info!("连接测试失败: protocol={} HTTP {status} 耗时{elapsed}ms", config.protocol);
        return Ok(serde_json::json!({
            "ok": false,
            "latencyMs": elapsed,
            "error": { "type": err_type, "status": status, "message": format!("HTTP {status}: {snippet}") },
        }));
    }
    log::info!("连接测试通过: protocol={} model={} 耗时{elapsed}ms", config.protocol, config.model);
    Ok(serde_json::json!({ "ok": true, "latencyMs": elapsed }))
}

/// 拉取模型列表(设置页模型下拉)。
/// - OpenAI 格式:GET {base}/models(Bearer),兼容网关(DeepSeek 等)同样支持
/// - Gemini:GET {base}/v1beta/models(x-goog-api-key),name 去 `models/` 前缀
/// - Claude:Anthropic 无公开模型列表接口 → 回退内置候选
#[tauri::command]
pub async fn ai_list_models(config: AiServiceConfig) -> AppResult<Vec<String>> {
    validate_protocol(&config.protocol)?;
    let base = config
        .base_url
        .as_deref()
        .unwrap_or(match config.protocol.as_str() {
            "claude" => "https://api.anthropic.com",
            "gemini" => "https://generativelanguage.googleapis.com",
            "deepseek" => "https://api.deepseek.com",
            _ => "https://api.openai.com/v1",
        })
        .trim_end_matches('/');

    let client = http_client();

    match config.protocol.as_str() {
        // DeepSeek 官方为 OpenAI 兼容协议:GET {base}/models
        "openai" | "deepseek" => {
            let url = format!("{base}/models");
            log::debug!("AI 模型列表请求: protocol={} URL: {url}(鉴权头已脱敏)", config.protocol);
            let resp = client
                .get(&url)
                .header("Authorization", format!("Bearer {}", config.api_key))
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err(AppError::from(format!("HTTP {}", resp.status().as_u16())));
            }
            let json: serde_json::Value = resp.json().await?;
            Ok(json
                .get("data")
                .and_then(|d| d.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(String::from))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default())
        }
        "gemini" => {
            let url = format!("{base}/v1beta/models?pageSize=100");
            log::debug!("AI 模型列表请求: protocol=gemini URL: {url}(key 走请求头,已脱敏)",);
            let resp = client
                .get(&url)
                .header("x-goog-api-key", &config.api_key)
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err(AppError::from(format!("HTTP {}", resp.status().as_u16())));
            }
            let json: serde_json::Value = resp.json().await?;
            Ok(json
                .get("models")
                .and_then(|m| m.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
                        .map(|n| n.strip_prefix("models/").unwrap_or(&n).to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default())
        }
        "claude" => Ok(vec![
            "claude-opus-5".to_string(),
            "claude-sonnet-5".to_string(),
            "claude-haiku-4-5-20251001".to_string(),
        ]),
        _ => unreachable!("protocol 已校验"),
    }
}

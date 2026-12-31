//! Blocking HTTP boundary. Only this module ever handles a bearer token.

use std::{
    fmt,
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Weak,
    },
    time::Duration,
};

use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use kotodama_proto::{ModelSpeed, VideoFrame};
use serde_json::{json, Value};
use ureq::{http::HeaderValue, tls::TlsConfig, Agent};
use url::{Host, Url};

use super::{audio::Recording, Charges, Outcome};

mod stream;

const MAX_JSON_BYTES: u64 = 256 * 1024;
const MAX_CONTENT_BYTES: usize = 32768;

#[derive(Clone)]
pub struct Config {
    pub base: String,
    pub model: String,
    pub speech_language: String,
}

// Even invalid configurations may be logged by a caller. Never print URLs.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectConfig").finish_non_exhaustive()
    }
}

const INVALID_BASE: &str =
    "Use an HTTPS API base or loopback HTTP without credentials, query or fragment";
const INVALID_KEY: &str = "Invalid KOTODAMA_API_KEY";
pub(super) const EMPTY_LIMIT: &str = "模型用完输出额度，没有返回操作。";
pub(super) const INCOMPLETE_STEP: &str = "模型的单步回复未完成，未发送操作。";
const INVALID_REPLY: &str = "The direct model returned an invalid or incomplete response";
const UNAVAILABLE: &str =
    "Cannot reach the direct model. Check the API base, TLS and server availability.";
pub(super) const RATE_LIMIT: &str = "当前模型的额度或请求频率受限（HTTP 429），请稍后再试。";
const SERVER_ERROR: &str = "Direct model service temporarily unavailable.";

// Only a bounded delta-seconds value may reach the UI. Never echo an
// arbitrary service header, quota message, account name or endpoint.
fn retry_seconds(header: &str) -> Option<u32> {
    let seconds = header.trim();
    if !seconds.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seconds.parse().ok().filter(|s| (1..=604_800).contains(s))
}

pub(super) fn recoverable(message: &str) -> bool {
    matches!(
        message,
        INVALID_REPLY | INCOMPLETE_STEP | EMPTY_LIMIT | UNAVAILABLE | RATE_LIMIT | SERVER_ERROR
    )
}

impl Config {
    pub fn valid_speech_language(language: &str) -> bool {
        matches!(language, "auto" | "zh-CN" | "zh-TW" | "en-US" | "off")
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            Self::valid_speech_language(&self.speech_language),
            "speech_language must be auto, zh-CN, zh-TW, en-US or off"
        );
        self.endpoint().map(|_| ())
    }

    fn endpoint(&self) -> Result<String> {
        ensure!(valid_model(&self.model), "Invalid direct model name");
        let invalid = || anyhow::anyhow!(INVALID_BASE);
        let rest = self
            .base
            .strip_prefix("https://")
            .or_else(|| self.base.strip_prefix("http://"))
            .ok_or_else(invalid)?;
        let authority = rest.split('/').next().unwrap_or_default();
        ensure!(
            !authority.is_empty()
                && !authority.contains(['@', '%'])
                && !rest.contains(['?', '#', '\\'])
                && !rest.contains(char::is_whitespace)
                && !rest.contains(char::is_control),
            INVALID_BASE
        );
        let mut url = Url::parse(&self.base).map_err(|_| invalid())?;
        ensure!(url.port() != Some(0), INVALID_BASE);
        // Pass the same canonical host to the HTTP client that we validated.
        // Resolve plaintext localhost ourselves, never via a proxy or DNS.
        if url.scheme() == "http" {
            match url.host().ok_or_else(invalid)? {
                Host::Domain("localhost" | "localhost.") => url
                    .set_ip_host(std::net::Ipv4Addr::LOCALHOST.into())
                    .map_err(|_| invalid())?,
                Host::Ipv4(ip) if ip.is_loopback() => (),
                Host::Ipv6(ip) if ip.is_loopback() => (),
                _ => return Err(invalid()),
            }
        }
        if url.path() == "/" {
            url.set_path("/v1");
        }
        let base = url.as_str().trim_end_matches('/');
        Ok(base
            .strip_suffix("/chat/completions")
            .unwrap_or(base)
            .to_owned())
    }
}

pub(super) fn valid_model(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.contains(char::is_control) && name.len() <= 512
}

pub(super) fn is_flash(model: &str) -> bool {
    model
        .rsplit('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("glm-5.3-flash"))
}

pub(super) enum Request {
    Vision {
        tools: Vec<&'static str>,
        text_only: bool,
        system: String,
        user: String,
        image: Arc<VideoFrame>,
        // Historical reference for read-only recall. The current frame stays in image.
        previous: Option<Arc<VideoFrame>>,
        tokens: u32,
        speed: ModelSpeed,
        #[cfg(target_os = "macos")]
        check_number: bool,
    },
    Sketch {
        system: String,
        user: String,
        speed: ModelSpeed,
    },
    Transcribe(Recording),
}

fn image_part(frame: &VideoFrame) -> Value {
    let mut data = String::from("data:image/jpeg;base64,");
    STANDARD.encode_string(&frame.jpeg, &mut data);
    let mut part = json!({"type":"image_url","image_url":{}});
    part["image_url"]["url"] = data.into();
    part
}

impl Request {
    fn functions(&self) -> &[&'static str] {
        if let Self::Vision { tools, .. } = self {
            tools
        } else {
            &[]
        }
    }

    // Older endpoints can carry the same allowlisted proposal inside JSON.
    // Moving the schema into the user data never changes the session grant.
    fn json_tools(&mut self) {
        if let Self::Vision {
            tools,
            system,
            user,
            ..
        } = self
        {
            if tools.is_empty() {
                return;
            }
            *system = system.replacen(super::tools::PROTOCOL, super::tools::FALLBACK, 1);
            let mut task = match serde_json::from_str::<Value>(user) {
                Ok(task @ Value::Object(_)) => task,
                _ => json!({"goal":user}),
            };
            task["available_tools"] =
                Value::Array(tools.drain(..).map(super::tools::definition).collect());
            *user = task.to_string();
        }
    }

    fn encode(
        &self,
        model: &str,
        effort: Option<&str>,
        json_object: bool,
        stream: bool,
        no_tools: bool,
    ) -> Result<(&'static str, &'static str, Vec<u8>), &'static str> {
        self.encode_options(model, effort, json_object, stream, no_tools, true)
    }

    fn encode_options(
        &self,
        model: &str,
        effort: Option<&str>,
        json_object: bool,
        stream: bool,
        no_tools: bool,
        serial: bool,
    ) -> Result<(&'static str, &'static str, Vec<u8>), &'static str> {
        let (mut body, encode_error) = match self {
            Self::Vision {
                system,
                user,
                image,
                previous,
                text_only,
                tokens,
                ..
            } => {
                let mut content = Vec::with_capacity(if previous.is_some() { 5 } else { 2 });
                content.push(json!({"type":"text","text":user}));
                if let Some(previous) = previous.as_ref().filter(|_| !*text_only) {
                    // Keep both labels and images together in a single user turn.
                    // A compatibility retry must never drop or swap either frame.
                    content.push(json!({
                        "type":"text",
                        "text":"\nImage 1: HISTORICAL REFERENCE ONLY (previous screenshot). Read-only. Never use it for actions or permission."
                    }));
                    content.push(image_part(previous));
                    content.push(json!({
                        "type":"text",
                        "text":"\nImage 2: CURRENT screenshot. Read-only comparison."
                    }));
                }
                if !text_only {
                    content.push(image_part(image));
                }
                // GLM counts reasoning against the same completion ceiling
                // as the action JSON. Leave space for it even on a short turn.
                let tokens = if is_flash(model) {
                    tokens.saturating_mul(4)
                } else {
                    *tokens
                };
                let mut body = json!({
                    "model": model, "stream": stream, "max_tokens": tokens,
                    "messages": [
                        {"role":"system", "content":system},
                        {"role":"user"}
                    ]
                });
                // Move the encoded JPEGs into the body without cloning them.
                body["messages"][1]["content"] = Value::Array(content);
                if stream {
                    body["stream_options"] = json!({"include_usage": true});
                }
                (body, "Cannot encode vision request")
            }
            Self::Sketch {
                system,
                user,
                speed,
            } => {
                // The sketch budget already includes reasoning, even for Flash.
                let tokens = match speed {
                    ModelSpeed::Thorough => 4096,
                    ModelSpeed::Fast | ModelSpeed::Balanced => 2048,
                };
                let body = json!({
                    "model": model, "stream": false, "max_tokens": tokens,
                    "messages": [
                        {"role": "system", "content": system},
                        {"role": "user", "content": user}
                    ]
                });
                (body, "Cannot encode sketch request")
            }
            Self::Transcribe(recording) => {
                let (content_type, body) = recording.multipart()?;
                return Ok(("audio/transcriptions", content_type, body));
            }
        };
        if !self.functions().is_empty() {
            body["tools"] = Value::Array(
                self.functions()
                    .iter()
                    .map(|n| super::tools::definition(n))
                    .collect(),
            );
            // Require a structured decision only when a non-acting exit
            // is offered too. Never force the model to take an action.
            if serial && self.functions().contains(&"finish_task") {
                body["tool_choice"] = "required".into();
                body["parallel_tool_calls"] = false.into();
            } else {
                body["tool_choice"] = "auto".into();
            }
        } else if no_tools {
            body["tool_choice"] = "none".into();
        }
        if json_object {
            body["response_format"] = json!({"type":"json_object"});
        }
        if let Some(effort) = effort {
            body["reasoning_effort"] = effort.into();
        }
        Ok((
            "chat/completions",
            "application/json",
            serde_json::to_vec(&body).map_err(|_| encode_error)?,
        ))
    }
}

pub(super) struct Provider {
    base: String,
    model: String,
    agent: Agent,
    unsupported: AtomicU16,
}

impl Provider {
    pub fn new(config: &Config) -> Result<Self> {
        let base = config.endpoint()?;
        let tls = TlsConfig::builder()
            .unversioned_rustls_crypto_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .build();
        let agent = Agent::config_builder()
            .tls_config(tls)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(8)))
            .timeout_global(Some(Duration::from_secs(90)))
            .build()
            .new_agent();
        Ok(Self {
            base,
            model: config.model.clone(),
            agent,
            unsupported: AtomicU16::new(0),
        })
    }

    // Read only for a configured HTTPS origin, never for the default local
    // Ollama server. The key is not a field, a URL component or a prompt.
    fn key(&self) -> Result<Option<String>, &'static str> {
        if !self.base.starts_with("https://") {
            return Ok(None);
        }
        match std::env::var("KOTODAMA_API_KEY") {
            Ok(key) if key.is_empty() => Ok(None),
            Ok(key) => Ok(Some(key)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(INVALID_KEY),
        }
    }

    pub fn call(
        &self,
        request: Request,
        live: &Weak<()>,
        usage: &mut dyn Charges,
    ) -> Outcome<String> {
        let key = self.key()?;
        #[cfg(target_os = "macos")]
        let request = if live.strong_count() != 0 {
            super::readback::annotate(request)
        } else {
            return Err("Request cancelled");
        };
        let mut retry_after = None;
        let result = self.perform_http(
            request,
            live,
            usage,
            key.as_deref(),
            |path, content_type, body| {
                let mut post = self
                    .agent
                    .post(format!("{}/{path}", self.base))
                    .header("Content-Type", content_type);
                if let Some(key) = &key {
                    post = post.header("Authorization", bearer(key)?);
                }
                let response = post.send(body).map_err(|_| UNAVAILABLE)?;
                let status = response.status().as_u16();
                if status == 429 {
                    retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(retry_seconds);
                }
                Ok((status, response.into_body()))
            },
        );
        if let (Err(RATE_LIMIT), Some(seconds)) = (&result, retry_after) {
            usage.rate_limit(seconds);
        }
        let text = result?;
        if key.as_ref().is_some_and(|k| text.contains(k)) {
            return Err(INVALID_REPLY);
        }
        Ok(text)
    }

    fn perform_http(
        &self,
        mut request: Request,
        live: &Weak<()>,
        usage: &mut dyn Charges,
        key: Option<&str>,
        mut send: impl FnMut(&str, &str, Vec<u8>) -> Outcome<(u16, ureq::Body)>,
    ) -> Outcome<String> {
        let effort_for = |speed, low, high| match speed {
            ModelSpeed::Fast => (Some("low"), low),
            ModelSpeed::Thorough => (Some("high"), high),
            ModelSpeed::Balanced => (None, 0),
        };
        // Cache effort support separately for image and text-only requests.
        let (effort, bit) = match request {
            Request::Vision { speed, .. } => effort_for(speed, 1, 2),
            Request::Sketch { speed, .. } => effort_for(speed, 4, 8),
            Request::Transcribe(_) => (None, 0),
        };
        // A desktop decision needs a JSON object regardless of the model name.
        // Negotiate inline on the real request, independently of SSE and effort.
        // Only a successful fallback teaches this connection to omit the option.
        const JSON_OBJECT: u16 = 16;
        const STREAM: u16 = 32;
        const NO_TOOLS: u16 = 64;
        const FUNCTIONS: u16 = 128;
        const SERIAL_TOOLS: u16 = 256;
        let unsupported = self.unsupported.load(Ordering::Relaxed);
        let mut effort = effort.filter(|_| unsupported & bit == 0);
        let vision = matches!(request, Request::Vision { .. });
        if unsupported & FUNCTIONS != 0 {
            request.json_tools();
        }
        let mut functions = !request.functions().is_empty();
        let mut json_object = vision && !functions && unsupported & JSON_OBJECT == 0;
        // Some compatible routers try to invoke ambient tools even when
        // no definitions are supplied. Allow only explicitly offered tools.
        let mut no_tools = vision && !functions && unsupported & NO_TOOLS == 0;
        let mut stream = vision
            && !functions
            && is_flash(&self.model)
            && unsupported & STREAM == 0
            && usage.wants_stream();
        let mut serial =
            unsupported & SERIAL_TOOLS == 0 && request.functions().contains(&"finish_task");
        let mut rejected = 0;
        let text = loop {
            let (path, content_type, body) = if serial {
                request.encode(&self.model, effort, json_object, stream, no_tools)?
            } else {
                request.encode_options(&self.model, effort, json_object, stream, no_tools, false)?
            };
            // An interrupt also prevents queued work and compatibility retries.
            if live.strong_count() == 0 {
                return Err("Request cancelled");
            }
            let (status, response) = send(path, content_type, body)?;
            if stream && (200..=299).contains(&status) {
                break stream::read(response, live, usage, key)?;
            }
            let bytes = response
                .into_with_config()
                .limit(MAX_JSON_BYTES)
                .read_to_vec()
                .map_err(|_| INVALID_REPLY)?;
            let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            if let Some(tokens) = reported_tokens(&json["usage"]) {
                usage.push(tokens);
            }
            // Retry only explicit rejections of optional parameters. A
            // generic failure or a possibly accepted request is never replayed.
            match status {
                200..=299 => (),
                400 | 422 => {
                    let before = rejected;
                    if functions && serial
                        && (rejects_parameter(&json,"parallel_tool_calls")
                            || rejects_parameter(&json,"tool_choice")) {
                        serial=false;
                        rejected |= SERIAL_TOOLS;
                        continue;
                    }
                    // Keep usage reporting on the fallback request too. Don't
                    // retry a stream without its optional usage trailer.
                    if stream && rejects_parameter(&json, "stream") {
                        stream = false;
                        rejected |= STREAM;
                    }
                    if functions
                        && (rejects_parameter(&json, "tools")
                            || rejects_parameter(&json, "tool_choice"))
                    {
                        request.json_tools();
                        functions = false;
                        rejected |= FUNCTIONS;
                        json_object = unsupported & JSON_OBJECT == 0;
                        no_tools = unsupported & NO_TOOLS == 0;
                    }
                    if no_tools && rejects_parameter(&json, "tool_choice") {
                        no_tools = false;
                        rejected |= NO_TOOLS;
                    }
                    if json_object && rejects_parameter(&json, "response_format") {
                        json_object = false;
                        rejected |= JSON_OBJECT;
                    }
                    if effort.is_some() && rejects_parameter(&json, "reasoning_effort") {
                        effort = None;
                        rejected |= bit;
                    }
                    if before == rejected {
                        return Err("Direct model request failed. Check model and media support.");
                    }
                    if live.strong_count() == 0 {
                        return Err("Request cancelled");
                    }
                    usage.before_retry()?;
                    continue;
                }
                300..=399 => return Err("Direct model redirects are disabled. Configure the final API base."),
                401 | 403 => return Err("Direct model authorization failed. Check the HTTPS endpoint and KOTODAMA_API_KEY."),
                404 => return Err("Direct model or endpoint not found. Check the API base and model name."),
                429 => return Err(RATE_LIMIT),
                500..=599 => return Err(SERVER_ERROR),
                _ => return Err("Direct model request failed. Check model and media support."),
            }
            if functions && empty_limit(&json) {
                return Err(EMPTY_LIMIT);
            }
            if functions
                && request.functions().contains(&"finish_task")
                && json["error"].is_null()
                && json["choices"].as_array().is_some_and(|a| a.len() == 1)
                && json["choices"][0]["finish_reason"] == "length"
            {
                return Err(INCOMPLETE_STEP);
            }
            if functions && json["choices"][0]["finish_reason"] == "tool_calls" {
                break function_call(&json, request.functions())?;
            }
            break content(&json, matches!(request, Request::Transcribe(_)))?;
        };
        if rejected != 0 {
            self.unsupported.fetch_or(rejected, Ordering::Relaxed);
        }
        Ok(text)
    }
}

fn rejects_parameter(body: &Value, parameter: &str) -> bool {
    // A generic error may echo the entire original request. Only look at the
    // diagnostic, and require evidence that this specific field was rejected.
    let error = body
        .get("error")
        .or_else(|| body.get("detail"))
        .unwrap_or(body);
    let rejected = |value: &Value| {
        let message = value
            .as_str()
            .or_else(|| value.get("message")?.as_str())
            .or_else(|| value.get("msg")?.as_str())
            .unwrap_or_default();
        let diagnostic = format!("{} {} {}", message, value["code"], value["type"])
            .to_ascii_lowercase()
            .replace('_', " ");
        // A location supplied by the server takes priority over words
        // elsewhere in the message, which may quote unrelated parameters.
        let matches_name = |name: &str| {
            name == parameter
                || parameter == "response_format" && name == "response_format.type"
                || parameter == "stream"
                    && matches!(name, "stream_options" | "stream_options.include_usage")
        };
        let named = if let Some(param) = value["param"].as_str() {
            matches_name(param)
        } else if let Some(parts) = value["loc"].as_array() {
            // A nested field inside a message is not a rejected request option.
            parts
                .iter()
                .filter_map(Value::as_str)
                .find(|name| *name != "body")
                .is_some_and(matches_name)
        } else if matches!(
            parameter,
            "stream" | "response_format" | "tool_choice" | "tools" | "parallel_tool_calls"
        ) {
            return rejects_option_message(&diagnostic, parameter);
        } else {
            diagnostic.contains(&parameter.replace('_', " "))
        };
        named
            && (parameter == "stream" && diagnostic.contains("must be false")
                || parameter == "tool_choice" && diagnostic.contains("only allowed")
                || [
                    "unsupported",
                    "not supported",
                    "not support",
                    "unknown",
                    "unexpected",
                    "unrecognized",
                    "not permitted",
                    "not allowed",
                    "extra forbidden",
                    "literal error",
                    "enum error",
                    "invalid parameter",
                    "invalid value",
                    "不支持",
                    "未知参数",
                    "无效参数",
                ]
                .iter()
                .any(|s| diagnostic.contains(s)))
    };
    match error {
        Value::Array(items) => items.iter().any(rejected),
        _ => rejected(error),
    }
}

// Without a field location, require the rejection to describe the option.
// An image error that also echoes response_format must not repeat the upload.
fn rejects_option_message(diagnostic: &str, parameter: &str) -> bool {
    // Parameter names may touch the surrounding Chinese text without spaces.
    let diagnostic = diagnostic
        .replace("不支持", " unsupported ")
        .replace("未知参数", " unknown ")
        .replace("无效参数", " invalid ")
        .replace("参数", " parameter ");
    let words: Vec<_> = diagnostic
        .split(|c: char| c.is_whitespace() || c.is_ascii_punctuation() || c == '：')
        .filter(|s| !s.is_empty())
        .collect();
    let (before, after) = if parameter == "parallel_tool_calls" {
        let Some(i) = words
            .windows(3)
            .position(|w| w == ["parallel", "tool", "calls"])
        else {
            return false;
        };
        (&words[..i], &words[i + 3..])
    } else if parameter == "tool_choice" {
        let Some(i) = words.windows(2).position(|w| w == ["tool", "choice"]) else {
            return false;
        };
        (&words[..i], &words[i + 2..])
    } else if parameter == "tools" {
        let Some(i) = words.iter().position(|w| *w == "tools") else {
            return false;
        };
        (&words[..i], &words[i + 1..])
    } else if parameter == "response_format" {
        let Some(i) = words.windows(2).position(|w| w == ["response", "format"]) else {
            return false;
        };
        let after = match &words[i + 2..] {
            ["of", "type", "json", "object", rest @ ..]
            | ["json", "object", rest @ ..]
            | ["type", rest @ ..] => rest,
            rest => rest,
        };
        (&words[..i], after)
    } else {
        let Some(i) = words
            .iter()
            .position(|w| matches!(*w, "stream" | "streaming"))
        else {
            return false;
        };
        let after = match &words[i + 1..] {
            ["options", "include", "usage", rest @ ..] | ["options" | "true", rest @ ..] => rest,
            rest => rest,
        };
        (&words[..i], after)
    };
    let before = match before {
        [prefix @ .., "parameter" | "parameters" | "argument" | "arguments" | "field" | "fields" | "option"]
        | [prefix @ .., "request", "argument", "supplied"] => prefix,
        prefix => prefix,
    };
    let after = after.strip_prefix(&["is"]).unwrap_or(after);
    matches!(
        before,
        [
            ..,
            "unsupported" | "unknown" | "unexpected" | "unrecognized" | "invalid"
        ] | [.., "not", "support"]
    ) || matches!(
        after,
        ["unsupported", ..] | ["not", "supported" | "permitted" | "allowed", ..]
    ) || parameter == "stream" && after.starts_with(&["must", "be", "false"])
        || parameter == "tool_choice" && after.starts_with(&["only", "allowed"])
}

fn reported_tokens(usage: &Value) -> Option<u64> {
    let pair = |a: &str, b: &str| usage[a].as_u64()?.checked_add(usage[b].as_u64()?);
    usage["total_tokens"]
        .as_u64()
        .or_else(|| pair("input_tokens", "output_tokens"))
        .or_else(|| pair("prompt_tokens", "completion_tokens"))
}

fn bearer(key: &str) -> Result<HeaderValue, &'static str> {
    if key.is_empty() || key.len() > 8192 || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(INVALID_KEY);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| INVALID_KEY)?;
    value.set_sensitive(true);
    Ok(value)
}

// A compatibility endpoint may serialize its internal notes as a single
// leading block. Discard the entire block. Never extract or carry forward
// an action, a tool call or a caption from inside it.
fn visible_part(raw: &str) -> Option<&str> {
    let text = raw.trim();
    if text.len() > MAX_CONTENT_BYTES {
        return None;
    }
    let Some(rest) = text.strip_prefix("<think>") else {
        return (!text.contains("<think>") && !text.contains("</think>")).then_some(text);
    };
    let (notes, visible) = rest.split_once("</think>")?;
    if notes.contains(['<', '>', '{', '}', '[', ']', '\0', '`'])
        || visible.contains("<think>")
        || visible.contains("</think>")
    {
        return None;
    }
    Some(visible.trim())
}

// A provider may wrap the same progress caption in a text-only object.
// Reject extra or duplicate fields and nested proposals, even if empty.
fn commentary(content: &Value) -> bool {
    if content.is_null() {
        return true;
    }
    let Some(s) = content
        .as_str()
        .and_then(visible_part)
        .filter(|s| s.len() <= 512)
    else {
        return false;
    };
    let plain = |s: &str| !s.contains(['{', '}', '[', ']', '<', '>', '`', '\0']);
    if plain(s) {
        return true;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Caption {
        text: String,
    }
    s.trim_start().starts_with('{')
        && serde_json::from_str::<Caption>(s).is_ok_and(|c| plain(&c.text))
}

// A short commentary accompanying a tool call is discarded, not executed or
// displayed. Reject competing structured replies and parallel actions. The
// session independently checks arguments and authority.
fn function_call(body: &Value, offered: &[&str]) -> Outcome<String> {
    let [choice] = body["choices"].as_array().ok_or(INVALID_REPLY)?.as_slice() else {
        return Err(INVALID_REPLY);
    };
    let message = &choice["message"];
    let [call] = message["tool_calls"]
        .as_array()
        .ok_or(INVALID_REPLY)?
        .as_slice()
    else {
        return Err(INVALID_REPLY);
    };
    if !body["error"].is_null()
        || choice["finish_reason"] != "tool_calls"
        || message["role"] != "assistant"
        || !message["function_call"].is_null()
        || !commentary(&message["content"])
        || call["type"] != "function"
    {
        return Err(INVALID_REPLY);
    }
    let function = &call["function"];
    let name = function["name"]
        .as_str()
        .filter(|n| offered.contains(n))
        .ok_or(INVALID_REPLY)?;
    let raw = function["arguments"]
        .as_str()
        .filter(|s| s.len() <= MAX_CONTENT_BYTES)
        .ok_or(INVALID_REPLY)?;
    let args: Value = serde_json::from_str(raw).map_err(|_| INVALID_REPLY)?;
    if !args.is_object() {
        return Err(INVALID_REPLY);
    }
    Ok(json!({"tool":{"name":name,"arguments":args}}).to_string())
}

// Text-only responses and streaming deltas must not contain tool calls.
fn assistant_message(message: &Value) -> bool {
    message.is_object()
        && (message["role"].is_null() || message["role"] == "assistant")
        && message["function_call"].is_null()
        && (message["tool_calls"].is_null()
            || message["tool_calls"].as_array().is_some_and(Vec::is_empty))
}

fn empty_limit(body: &Value) -> bool {
    let first = &body["choices"][0];
    let msg = &first["message"];
    body["error"].is_null()
        && body["choices"].as_array().is_some_and(|a| a.len() == 1)
        && first["finish_reason"] == "length"
        && assistant_message(msg)
        && (msg["content"].is_null() || msg["content"].as_str().is_some_and(str::is_empty))
}

fn content(body: &Value, transcription: bool) -> Result<String, &'static str> {
    let text = if transcription {
        &body["text"]
    } else {
        let choice = &body["choices"][0];
        if !body["error"].is_null()
            || !assistant_message(&choice["message"])
            || (!choice["finish_reason"].is_null() && choice["finish_reason"] != "stop")
        {
            return Err(INVALID_REPLY);
        }
        &choice["message"]["content"]
    };
    text.as_str()
        .and_then(|s| {
            if transcription {
                Some(s.trim())
            } else {
                visible_part(s)
            }
        })
        .filter(|s| !s.is_empty() && s.len() <= MAX_CONTENT_BYTES)
        .map(str::to_owned)
        .ok_or(INVALID_REPLY)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod frames;
    mod streaming;

    impl Provider {
        fn perform(
            &self,
            request: Request,
            live: &Weak<()>,
            usage: &mut dyn Charges,
            mut send: impl FnMut(&str, &str, Vec<u8>) -> Outcome<(u16, Value)>,
        ) -> Outcome<String> {
            self.perform_http(request, live, usage, None, |path, mime, bytes| {
                let (status, json) = send(path, mime, bytes)?;
                Ok((status, ureq::Body::builder().data(json.to_string())))
            })
        }
    }

    fn config(base: &str) -> Config {
        Config {
            base: base.into(),
            model: "vision:8b".into(),
            speech_language: "auto".into(),
        }
    }

    #[test]
    fn rate_limit_advice_only_uses_bounded_seconds() {
        assert_eq!(retry_seconds(" 3771 "), Some(3771));
        for invalid in [
            "",
            "0",
            "-1",
            "+20",
            "604801",
            "3600; token",
            "12\nheader",
            "a date",
        ] {
            assert_eq!(retry_seconds(invalid), None);
        }
    }

    fn vision(speed: ModelSpeed) -> Request {
        Request::Vision {
            tools: vec![],
            text_only: false,
            system: "standing".into(),
            user: "看这里".into(),
            previous: None,
            tokens: 500,
            #[cfg(target_os = "macos")]
            check_number: false,
            speed,
            image: Arc::new(VideoFrame {
                seq: 1,
                ts_us: 0,
                width: 1,
                height: 1,
                jpeg: vec![255, 216, 255, 217],
            }),
        }
    }

    #[test]
    fn only_a_clean_empty_length_stop_can_request_more_room() {
        let mut body = json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":""}}]});
        assert!(empty_limit(&body));
        body["choices"][0]["message"]["content"] = json!("partial input");
        assert!(!empty_limit(&body));
        body["choices"][0]["message"]["content"] = Value::Null;
        body["choices"][0]["message"]["tool_calls"] = json!([{"type":"function"}]);
        assert!(!empty_limit(&body));
        body["choices"][0]["message"]["tool_calls"] = Value::Null;
        body["choices"][0]["finish_reason"] = json!("stop");
        assert!(!empty_limit(&body));
    }

    #[test]
    fn launch_choice_is_text_only_with_one_constrained_function_and_compatible_fallback() {
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut attempts = 0;
        for _ in 0..2 {
            let mut request = vision(ModelSpeed::Balanced);
            let Request::Vision {
                tools,
                text_only,
                previous,
                image,
                ..
            } = &mut request
            else {
                panic!()
            };
            tools.push("open_browser");
            *text_only = true;
            *previous = Some(image.clone());
            let result=provider.perform(request,&Arc::downgrade(&live),&mut usage,|_,_,bytes|{
                let body:Value=serde_json::from_slice(&bytes).unwrap();
                attempts+=1;
                assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(),1);
                assert!(!body.to_string().contains("image_url"));
                if attempts==1 {
                    assert_eq!(body["tools"][0]["function"]["name"],"open_browser");
                    assert_eq!(body["tool_choice"],"auto");
                    assert!(body.get("response_format").is_none());
                    return Ok((422,json!({"error":{"param":"tools","message":"unsupported tools"}})));
                }
                assert!(body.get("tools").is_none());
                assert_eq!(body["tool_choice"],"none");
                let task:Value=serde_json::from_str(body["messages"][1]["content"][0]["text"].as_str().unwrap()).unwrap();
                assert_eq!(task["available_tools"][0]["function"]["name"],"open_browser");
                Ok((200,json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{}"}}]})))
            });
            assert_eq!(result.unwrap(), "{}");
        }
        assert_eq!(attempts, 3);
    }
    #[test]
    fn structured_decisions_can_fall_back_without_losing_the_tool_list() {
        for field in ["tool_choice", "parallel_tool_calls"] {
            let provider = Provider::new(&config("https://example.test/v1")).unwrap();
            let live = Arc::new(());
            let mut attempts = 0;
            for _ in 0..2 {
                let mut request = vision(ModelSpeed::Balanced);
                if let Request::Vision { tools, .. } = &mut request {
                    *tools = vec!["edit_document", "finish_task"];
                }
                provider.perform(request, &Arc::downgrade(&live), &mut vec![], |_,_,bytes| {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    attempts += 1;
                    assert_eq!(body["tools"][1]["function"]["name"], "finish_task");
                    if attempts == 1 {
                        assert_eq!(body["tool_choice"], "required");
                        return Ok((422, json!({"error":{"param":field,"code":"unsupported_parameter"}})));
                    }
                    assert_eq!(body["tool_choice"], "auto");
                    assert!(body.get("parallel_tool_calls").is_none());
                    Ok((200, json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{}"}}]})))
                }).unwrap();
            }
            assert_eq!(attempts, 3);
        }
    }

    #[test]
    fn serial_desktop_calls_negotiate_only_explicit_rejections() {
        let mut req = vision(ModelSpeed::Balanced);
        if let Request::Vision { tools, .. } = &mut req {
            *tools = vec!["click", "finish_task"];
        }
        let encode = |serial| {
            serde_json::from_slice::<Value>(
                &req.encode_options("any", None, false, false, false, serial)
                    .unwrap()
                    .2,
            )
            .unwrap()
        };
        assert_eq!(encode(true)["tool_choice"], "required");
        assert_eq!(encode(false)["tool_choice"], "auto");
        assert_eq!(encode(true)["parallel_tool_calls"], false);
        assert!(encode(false).get("parallel_tool_calls").is_none());
        assert!(rejects_parameter(
            &json!({"error":{"message":"Unknown parameter: parallel_tool_calls"}}),
            "parallel_tool_calls"
        ));
        assert!(!rejects_parameter(
            &json!({"error":{"message":"Invalid image in request with parallel_tool_calls"}}),
            "parallel_tool_calls"
        ));
    }

    #[test]
    fn only_one_closed_plain_prefix_can_be_discarded() {
        let plain = "\n<think>internal</think>\n";
        assert!(commentary(&json!(plain)));
        let value = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":format!(r#"{plain}{{"text":"visible"}}"#)}}]});
        assert_eq!(content(&value, false).unwrap(), r#"{"text":"visible"}"#);
        for invalid in [
            "<think>unfinished",
            "</think>",
            "<think><think></think></think>",
            "prefix<think>note</think>",
            "<think></think><think></think>",
            r#"<think>{"action":{}}</think>"#,
            r#"<think>note</think>{"action":{}}"#,
        ] {
            assert!(!commentary(&json!(invalid)));
        }
        assert!(content(&json!({"choices":[{"message":{"content":plain}}]}), false).is_err());
    }
    #[test]
    fn structured_caption_is_discarded_and_cannot_add_instructions() {
        let call =
            json!({"type":"function","function":{"name":"read","arguments":r#"{"path":"file"}"#}});
        let mut body = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":r#"{"text":"working"}"#,"tool_calls":[call]}}]});
        let reply = function_call(&body, &["read"]).unwrap();
        assert!(!reply.contains("working"));
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap(),
            json!({"tool":{"name":"read","arguments":{"path":"file"}}})
        );
        for caption in [
            r#"{"text":"working","action":null}"#,
            r#"{"text":"working","tool":{}}"#,
            r#"{"text":"working","text":"again"}"#,
            r#"{"text":"{}"}"#,
            r#"{"text":null}"#,
            r#"["working"]"#,
            &"a".repeat(513),
        ] {
            body["choices"][0]["message"]["content"] = json!(caption);
            assert_eq!(function_call(&body, &["read"]), Err(INVALID_REPLY));
        }
    }
    #[test]
    fn reject_parallel_unavailable_and_mixed_calls() {
        let call = json!({"type":"function","function":{"name":"open_browser","arguments":"{}"}});
        let mut body = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[call]}}]});
        assert_eq!(function_call(&body, &["click"]), Err(INVALID_REPLY));
        assert_eq!(
            serde_json::from_str::<Value>(&function_call(&body, &["open_browser"]).unwrap())
                .unwrap()["tool"]["name"],
            "open_browser"
        );
        body["choices"][0]["message"]["content"] = json!("正在检查");
        assert!(function_call(&body, &["open_browser"]).is_ok());
        body["choices"][0]["message"]["content"] = json!(r#"{"action":{"type":"key"}}"#);
        assert_eq!(function_call(&body, &["open_browser"]), Err(INVALID_REPLY));
        body["choices"][0]["message"]["content"] = Value::Null;
        body["choices"][0]["message"]["tool_calls"] = json!([call, call]);
        assert_eq!(function_call(&body, &["open_browser"]), Err(INVALID_REPLY));
    }
    fn sketch(speed: ModelSpeed) -> Request {
        Request::Sketch {
            system: "Return drawing commands".into(),
            user: "直接在屏幕上画一只兔子".into(),
            speed,
        }
    }

    #[test]
    fn sketch_sends_only_text_with_a_fixed_budget_for_each_speed() {
        let mut cfg = config("https://example.test/v1");
        cfg.model = "glm/GLM-5.3-Flash".into();
        let provider = Provider::new(&cfg).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        for (speed, tokens, effort) in [
            (ModelSpeed::Fast, 2048, Some("low")),
            (ModelSpeed::Balanced, 2048, None),
            (ModelSpeed::Thorough, 4096, Some("high")),
        ] {
            let answer = provider
                .perform(sketch(speed), &Arc::downgrade(&live), &mut usage, |path, mime, bytes| {
                    assert_eq!(path, "chat/completions");
                    assert_eq!(mime, "application/json");
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let mut expected = json!({
                        "model": cfg.model, "stream": false, "max_tokens": tokens,
                        "messages": [
                            {"role": "system", "content": "Return drawing commands"},
                            {"role": "user", "content": "直接在屏幕上画一只兔子"}
                        ]
                    });
                    if let Some(effort) = effort {
                        expected["reasoning_effort"] = effort.into();
                    }
                    assert_eq!(body, expected);
                    Ok((200, json!({
                        "choices": [{"finish_reason":"stop","message":{"content":"drawing"}}],
                        "usage": {"prompt_tokens":3,"completion_tokens":7}
                    })))
                })
                .unwrap();
            assert_eq!(answer, "drawing");
        }
        assert_eq!(usage, [10, 10, 10]);
    }

    #[test]
    fn sketch_fallback_preserves_budget_and_charges_truncated_replies() {
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut calls = 0;
        let result = provider.perform(
            sketch(ModelSpeed::Thorough),
            &Arc::downgrade(&live),
            &mut usage,
            |_, _, bytes| {
                calls += 1;
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["max_tokens"], 4096);
                if calls == 1 {
                    assert_eq!(body["reasoning_effort"], "high");
                    return Ok((
                        422,
                        json!({"error":"unsupported reasoning_effort","usage":{"total_tokens":1}}),
                    ));
                }
                assert!(body.get("reasoning_effort").is_none());
                Ok((
                    200,
                    json!({
                        "choices":[{"finish_reason":"length","message":{"content":"partial"}}],
                        "usage":{"total_tokens":4100}
                    }),
                ))
            },
        );
        assert_eq!(result, Err(INVALID_REPLY));
        assert_eq!(calls, 2);
        assert_eq!(usage, [1, 4100]);
    }

    #[test]
    fn sketch_fallback_does_not_disable_vision_effort() {
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut efforts = vec![];
        for request in [
            sketch(ModelSpeed::Fast),
            sketch(ModelSpeed::Fast),
            vision(ModelSpeed::Fast),
            sketch(ModelSpeed::Thorough),
        ] {
            provider
                .perform(
                    request,
                    &Arc::downgrade(&live),
                    &mut usage,
                    |_, _, bytes| {
                        let body: Value = serde_json::from_slice(&bytes).unwrap();
                        efforts.push(body["reasoning_effort"].clone());
                        if efforts.len() == 1 {
                            return Ok((400, json!({"error":"unsupported reasoning_effort"})));
                        }
                        Ok((200, json!({"choices":[{"message":{"content":"ok"}}]})))
                    },
                )
                .unwrap();
        }
        assert_eq!(
            efforts,
            [
                json!("low"),
                Value::Null,
                Value::Null,
                json!("low"),
                json!("high")
            ]
        );
    }

    #[test]
    fn canonical_destinations_no_redirects_proxies_or_plaintext_keys() {
        for (base, canonical) in [
            ("http://127.0.0.1:11434/v1/", "http://127.0.0.1:11434/v1"),
            ("http://LOCALHOST:8080", "http://127.0.0.1:8080/v1"),
            ("http://[::1]/v1", "http://[::1]/v1"),
            (
                "https://example.test/compatible/v1/chat/completions",
                "https://example.test/compatible/v1",
            ),
        ] {
            let provider = Provider::new(&config(base)).unwrap();
            assert_eq!(provider.base, canonical);
            assert_eq!(provider.agent.config().max_redirects(), 0);
            assert!(provider.agent.config().proxy().is_none());
            if base.starts_with("http:") {
                assert!(provider.key().unwrap().is_none());
            }
        }
        for base in [
            "http://localhost.example.test",
            "http://10.0.0.1",
            "http://[::2]",
            "http://localhost@other.test",
            "https://private@example.test",
            "https://@host",
            "https:///private",
            "https://example.test:bad",
            "https://example.test/?q=private",
            "https://example.test#private",
            "https://localhost\\@private",
            "file:///private",
            "http://127.0.0.1\n.bad",
        ] {
            let cfg = config(base);
            let error = cfg.validate().unwrap_err();
            assert!(!format!("{cfg:?} {error:?}").contains("private"));
        }
        let header = bearer("example-test-value").unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("example-test-value"));
        assert!(bearer("example\r\nx: header").is_err());
        let mut bad = config("https://example.test");
        bad.model = "  ".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn flash_completion_budget_includes_reasoning_without_changing_other_models() {
        for (model, expected) in [
            ("glm/glm-5.3-flash", 2000),
            ("GLM-5.3-Flash", 2000),
            ("not-glm-5.3-flash", 500),
            ("other", 500),
        ] {
            let (_, _, bytes) = vision(ModelSpeed::Balanced)
                .encode(model, None, false, false, false)
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["max_tokens"], expected);
            assert_eq!(body["model"], model);
        }
    }

    #[test]
    fn vision_disables_tool_calls_and_only_retries_an_explicit_rejection() {
        let p = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut calls = 0;
        for _ in 0..2 {
            p.perform(vision(ModelSpeed::Balanced),&Arc::downgrade(&live),&mut usage,|_,_,bytes|{
                calls+=1;
                let body:Value=serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["response_format"],json!({"type":"json_object"}));
                assert!(body.get("tools").is_none());
                if calls==1 {
                    assert_eq!(body["tool_choice"],"none");
                    return Ok((400,json!({"error":{"message":"tool_choice is only allowed when tools are specified"},"usage":{"total_tokens":1}})))
                }
                assert!(body.get("tool_choice").is_none());
                Ok((200,json!({"choices":[{"message":{"content":"{}"}}]})))
            }).unwrap();
        }
        assert_eq!(calls, 3);
        assert_eq!(usage, [1]);
        assert!(!rejects_parameter(
            &json!({"error":"Unsupported image; tool_choice=none"}),
            "tool_choice"
        ));
        assert!(rejects_parameter(
            &json!({"error":{"param":"tool_choice","code":"unsupported_parameter"}}),
            "tool_choice"
        ));
    }

    #[test]
    fn json_support_is_independent_from_effort_and_never_replays_a_generic_error() {
        let cfg = config("http://127.0.0.1:3425/v1");
        let p = Provider::new(&cfg).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut calls = vec![];
        for speed in [ModelSpeed::Fast, ModelSpeed::Fast, ModelSpeed::Thorough] {
            let answer = p
                .perform(vision(speed), &Arc::downgrade(&live), &mut usage, |_, _, bytes| {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    calls.push((body["response_format"].clone(), body["reasoning_effort"].clone()));
                    match calls.len() {
                        1 => Ok((422, json!({
                            "error":"unsupported response_format", "usage":{"total_tokens":2}
                        }))),
                        2 => Ok((400, json!({
                            "detail":"reasoning effort not supported", "usage":{"total_tokens":3}
                        }))),
                        _ => Ok((200, json!({
                            "choices":[{"message":{"content":"answer"}}], "usage":{"total_tokens":7}
                        }))),
                    }
                })
                .unwrap();
            assert_eq!(answer, "answer");
        }
        assert_eq!(
            calls,
            [
                (json!({"type":"json_object"}), json!("low")),
                (Value::Null, json!("low")),
                (Value::Null, Value::Null),
                (Value::Null, Value::Null),
                (Value::Null, json!("high")),
            ]
        );
        assert_eq!(usage, [2, 3, 7, 7, 7]);

        let p = Provider::new(&cfg).unwrap();
        for (status, error) in [
            (400, json!({"error":"invalid request"})),
            (
                400,
                json!({"error":"Unsupported image; response_format=json_object"}),
            ),
            (
                422,
                json!({"detail":[{"loc":["body","messages",0,"response_format"],"type":"extra_forbidden"}]}),
            ),
            (
                400,
                json!({"error":{"param":"messages","message":"Unsupported image type, response_format=json_object"}}),
            ),
            (
                422,
                json!({"detail":[{"loc":["body","messages"],"msg":"unsupported image, response format expected"}]}),
            ),
            (
                422,
                json!({"error":"invalid request","request":{"response_format":"json_object"}}),
            ),
            (
                400,
                json!({"error":{"message":"bad request","param":"other","input":{"response_format":{}}}}),
            ),
            (
                400,
                json!({"error":"不支持输入图片。response_format=json_object"}),
            ),
            (503, json!({"error":"response_format not supported"})),
        ] {
            let mut sent = 0;
            let result = p.perform(
                vision(ModelSpeed::Balanced),
                &Arc::downgrade(&live),
                &mut usage,
                |_, _, bytes| {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["response_format"], json!({"type":"json_object"}));
                    sent += 1;
                    Ok((status, error.clone()))
                },
            );
            assert!(result.is_err());
            assert_eq!(sent, 1);
        }
    }

    #[test]
    fn only_explicit_format_errors_allow_a_compatibility_retry() {
        for message in [
            "Unrecognized request argument supplied: response_format",
            "response_format of type 'json_object' is not supported",
            "This endpoint does not support response_format",
            "Unknown field: response_format",
            "response_format.type not supported",
            "该模型不支持参数response_format",
            "未知参数：response_format",
            "response_format不支持",
        ] {
            assert!(
                rejects_parameter(&json!({"error":message}), "response_format"),
                "{message}"
            );
        }
    }

    #[test]
    fn failed_fallback_does_not_disable_json_on_the_next_request() {
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut formats = vec![];
        for _ in 0..2 {
            let result = provider.perform(
                vision(ModelSpeed::Balanced),
                &Arc::downgrade(&live),
                &mut usage,
                |_, _, bytes| {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    formats.push(body.get("response_format").is_some());
                    if formats.len() == 1 {
                        Ok((400, json!({"error":"unsupported response_format"})))
                    } else {
                        Ok((503, json!({"error":"temporarily unavailable"})))
                    }
                },
            );
            assert_eq!(result, Err(SERVER_ERROR));
        }
        assert_eq!(formats, [true, false, true]);
    }

    #[test]
    fn a_tool_call_cannot_smuggle_an_action_through_a_nonstreaming_reply() {
        let content = r#"{"intent":"navigate","action":{"type":"key","combo":"enter"}}"#;
        for extra in [
            json!({"role":"tool"}),
            json!({"tool_calls":[{"type":"function"}]}),
            json!({"function_call":{"name":"unrequested"}}),
        ] {
            let mut msg = extra;
            msg["content"] = json!(content);
            let body = json!({"choices":[{"finish_reason":"stop","message":msg}]});
            assert_eq!(super::content(&body, false), Err(INVALID_REPLY));
        }
        let ordinary =
            json!({"choices":[{"message":{"content":content,"role":"assistant","tool_calls":[]}}]});
        assert_eq!(super::content(&ordinary, false).unwrap(), content);
    }

    #[test]
    fn vision_negotiates_json_per_connection_regardless_of_the_model_name() {
        for model in [
            "arbitrary",
            "org/vision:latest",
            "test/unknown-alias",
            "glm/glm-5.3-flash",
        ] {
            let mut cfg = config("https://example.test/v1");
            cfg.model = model.into();
            let live = Arc::new(());
            let mut usage = vec![];
            for _ in 0..2 {
                let provider = Provider::new(&cfg).unwrap();
                let mut calls = 0;
                let mut first = None;
                for _ in 0..2 {
                    let result = provider.perform(
                        vision(ModelSpeed::Balanced),
                        &Arc::downgrade(&live),
                        &mut usage,
                        |_, _, bytes| {
                            let mut body: Value = serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(body["model"], model);
                            assert_eq!(body["stream"], false);
                            assert!(body.get("tools").is_none());
                            calls += 1;
                            if calls == 1 {
                                assert_eq!(body.as_object_mut().unwrap().remove("response_format"), Some(json!({"type":"json_object"})));
                                first = Some(body);
                                return Ok((400, json!({"error":{"param":"response_format.type","code":"unsupported_value"}})));
                            }
                            assert_eq!(Some(&body), first.as_ref());
                            Ok((200, json!({"choices":[{"message":{"content":"{}"}}]})))
                        },
                    );
                    assert_eq!(result, Ok("{}".to_owned()));
                }
                assert_eq!(
                    calls, 3,
                    "the next request must remember this connection's fallback"
                );
            }
        }
    }

    #[test]
    fn flash_format_fallback_handles_both_options_and_respects_cancellation() {
        assert!(rejects_parameter(
            &json!({"detail":[{"loc":["body","response_format"],"type":"extra_forbidden"}]}),
            "response_format"
        ));
        assert!(rejects_parameter(
            &json!({"error":{"param":"response_format","code":"unsupported_parameter"}}),
            "response_format"
        ));
        assert!(rejects_parameter(
            &json!({"detail":[{"loc":["body","reasoning_effort"],"type":"literal_error","msg":"Input should be 'medium'"}]}),
            "reasoning_effort"
        ));
        let mut cfg = config("https://example.test/v1");
        cfg.model = "GLM-5.3-Flash".into();
        let p = Provider::new(&cfg).unwrap();
        let mut live = Some(Arc::new(()));
        let weak = Arc::downgrade(live.as_ref().unwrap());
        let mut usage = vec![];
        let cancelled = p.perform(vision(ModelSpeed::Fast), &weak, &mut usage, |_, _, _| {
            assert!(live.take().is_some());
            Ok((
                422,
                json!({"detail":"unsupported response format","usage":{"total_tokens":3}}),
            ))
        });
        assert_eq!(cancelled, Err("Request cancelled"));
        let live = Arc::new(());
        let mut calls = vec![];
        for request in [vision(ModelSpeed::Fast), sketch(ModelSpeed::Fast)] {
            p.perform(request, &Arc::downgrade(&live), &mut usage, |_, _, bytes| {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                calls.push((body["response_format"].clone(), body["reasoning_effort"].clone()));
                if calls.len() == 1 {
                    return Ok((400, json!({
                        "error":{"message":"unknown fields response_format and reasoning_effort"},
                        "usage":{"total_tokens":5}
                    })));
                }
                Ok((200, json!({
                    "choices":[{"message":{"content":"answer"}}], "usage":{"total_tokens":8}
                })))
            }).unwrap();
        }
        assert_eq!(
            calls,
            [
                (json!({"type":"json_object"}), json!("low")),
                (Value::Null, Value::Null),
                (Value::Null, json!("low")),
            ]
        );
        assert_eq!(usage, [3, 5, 8, 8]);
    }

    #[test]
    fn multimodal_body_and_adaptive_effort_charge_each_http_response_once() {
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        let live = Arc::new(());
        let mut usage = vec![];
        let mut calls = vec![];
        for speed in [
            ModelSpeed::Fast,
            ModelSpeed::Fast,
            ModelSpeed::Balanced,
            ModelSpeed::Thorough,
        ] {
            let answer = provider.perform(vision(speed), &Arc::downgrade(&live), &mut usage, |path, mime, bytes| {
                assert_eq!(path, "chat/completions");
                assert_eq!(mime, "application/json");
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["messages"][0]["role"], "system");
                assert_eq!(body["messages"][1]["content"][0]["text"], "看这里");
                assert_eq!(body["messages"][1]["content"][1]["image_url"]["url"], "data:image/jpeg;base64,/9j/2Q==");
                assert_eq!(body["response_format"], json!({"type":"json_object"}));
                calls.push(body["reasoning_effort"].clone());
                if calls.len() == 1 {
                    return Ok((422, json!({"error":{"message":"reasoning_effort not supported"},"usage":{"total_tokens":1}})));
                }
                Ok((200, json!({"choices":[{"message":{"content":"answer"}}],
                    "usage":{"total_tokens":9,"input_tokens":6,"output_tokens":2}})))
            }).unwrap();
            assert_eq!(answer, "answer");
        }
        assert_eq!(
            calls,
            vec![
                json!("low"),
                Value::Null,
                Value::Null,
                Value::Null,
                json!("high")
            ]
        );
        assert_eq!(usage, [1, 9, 9, 9, 9]);
    }

    #[test]
    fn errors_and_cancellation_never_replay_or_estimate_tokens() {
        assert_eq!(
            reported_tokens(&json!({"input_tokens":6,"output_tokens":2})),
            Some(8)
        );
        assert_eq!(
            reported_tokens(&json!({"prompt_tokens":5,"completion_tokens":7})),
            Some(12)
        );
        assert_eq!(reported_tokens(&json!({"total_tokens":0})), Some(0));
        for usage in [
            Value::Null,
            json!({"input_tokens":6}),
            json!({"total_tokens":-1}),
            json!({"input_tokens":u64::MAX,"output_tokens":1}),
        ] {
            assert_eq!(reported_tokens(&usage), None);
        }
        let provider = Provider::new(&config("https://example.test/v1")).unwrap();
        for status in [200, 302, 400, 401, 429, 500] {
            let mut usage = vec![];
            let live = Arc::new(());
            let error = provider
                .perform(
                    vision(ModelSpeed::Fast),
                    &Arc::downgrade(&live),
                    &mut usage,
                    |_, _, _| {
                        Ok((
                            status,
                            json!({"usage":{"input_tokens":5,"output_tokens":4},"error":"private",
                    "choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}),
                        ))
                    },
                )
                .unwrap_err();
            assert!(!error.contains("private"));
            assert_eq!(usage, [9]);
        }
        for request in [vision(ModelSpeed::Fast), sketch(ModelSpeed::Fast)] {
            let mut usage = vec![];
            let mut live = Some(Arc::new(()));
            let weak = Arc::downgrade(live.as_ref().unwrap());
            let result = provider.perform(request, &weak, &mut usage, |_, _, _| {
                assert!(live.take().is_some());
                Ok((
                    400,
                    json!({"error":"unsupported reasoning_effort", "usage":{"total_tokens":12}}),
                ))
            });
            assert_eq!(result, Err("Request cancelled"));
            assert_eq!(usage, [12]);
        }
    }
}

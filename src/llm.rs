//! A blocking client for OpenAI-compatible Chat Completions endpoints, used for
//! evaluation and enrichment.
//!
//! The endpoint comes from `[llm]` (`base_url`, else `OPENAI_BASE_URL`, else
//! OpenAI) and the key from the environment variable `llm.api_key_env`; the key
//! is never logged or stored. The key is optional: with the variable unset or
//! empty no `Authorization` header is sent (local OpenAI-compatible servers),
//! except for the hosted providers in [`REQUIRES_KEY`], which fail early. Requests go through the shared
//! [`ClientPool`](crate::net::ClientPool) (the `llm` proxy scope, when
//! `llm.use_proxy`), are limited by `llm.max_concurrency` and
//! `llm.requests_per_minute` across the whole process, and are retried with
//! backoff on HTTP 429 and 5xx (honoring `Retry-After`).

use std::{
    collections::VecDeque,
    io::Read,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER},
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    config::{Config, ProxyScope},
    net::{ClientPool, Failure},
};

/// Hosts (and their subdomains) that never answer without a key.
const REQUIRES_KEY: [&str; 2] = ["api.openai.com", "openrouter.ai"];

/// Responses larger than this are refused.
const RESPONSE_LIMIT: usize = 1024 * 1024;
const MAX_ATTEMPTS: usize = 4;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// The provider kept answering HTTP 429 after the retries.
#[derive(Debug)]
pub struct RateLimited;

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the LLM provider rate limit was reached (HTTP 429)")
    }
}

impl std::error::Error for RateLimited {}

/// A picture attached to a request.
#[derive(Debug, Clone, Copy)]
pub struct Image<'a> {
    pub mime: &'a str,
    pub bytes: &'a [u8],
}

/// One chat request: an optional system message, then the user's text and picture.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub system: Option<&'a str>,
    pub prompt: &'a str,
    pub image: Option<Image<'a>>,
    /// Ask for a JSON object (`response_format: json_object`).
    pub json: bool,
    pub max_tokens: Option<u32>,
}

/// The model's answer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub model: String,
}

/// The JSON body of a chat request.
pub fn chat_body(model: &str, request: &Request<'_>, json_mode: bool) -> Result<Value> {
    let mut messages = Vec::new();
    if let Some(system) = request.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    let content = match request.image {
        None => json!(request.prompt),
        Some(image) => {
            ensure!(!image.bytes.is_empty(), "the image is empty");
            ensure!(
                matches!(
                    image.mime,
                    "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                ),
                "image format is unsupported for remote models"
            );
            let url = format!(
                "data:{};base64,{}",
                image.mime,
                STANDARD.encode(image.bytes)
            );
            json!([
                { "type": "text", "text": request.prompt },
                { "type": "image_url", "image_url": { "url": url } }
            ])
        }
    };
    messages.push(json!({ "role": "user", "content": content }));
    let mut body = json!({ "model": model, "stream": false, "messages": messages });
    if json_mode {
        body["response_format"] = json!({ "type": "json_object" });
    }
    if let Some(max) = request.max_tokens {
        body["max_tokens"] = json!(max);
    }
    Ok(body)
}

/// The assistant's text of a Chat Completions response. Provider errors and
/// answers are not echoed: they can repeat private prompts.
pub fn parse_completion(body: &[u8]) -> Result<String> {
    #[derive(Deserialize)]
    struct Completion {
        #[serde(default)]
        choices: Vec<Choice>,
        error: Option<Value>,
    }

    #[derive(Deserialize)]
    struct Choice {
        finish_reason: Option<String>,
        message: Message,
    }

    #[derive(Deserialize)]
    struct Message {
        role: String,
        content: Option<String>,
        refusal: Option<String>,
    }

    let completion: Completion =
        serde_json::from_slice(body).map_err(|_| anyhow!("invalid completion envelope"))?;
    ensure!(completion.error.is_none(), "the provider returned an error");
    let [choice] = completion.choices.as_slice() else {
        bail!("a completion must contain exactly one choice");
    };
    ensure!(
        matches!(choice.finish_reason.as_deref(), Some("stop") | None),
        "the completion did not finish normally"
    );
    ensure!(
        choice.message.role == "assistant" && choice.message.refusal.is_none(),
        "the completion was refused or did not contain an assistant answer"
    );
    choice
        .message
        .content
        .clone()
        .context("the completion did not contain text")
}

/// Parse a JSON object from a model's answer. Servers that ignore
/// `response_format` often wrap it in a Markdown fence or add a sentence around
/// it; both are tolerated here.
pub fn extract_json(text: &str) -> Result<Value> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && value.is_object()
    {
        return Ok(value);
    }
    let unfenced = strip_fence(trimmed);
    if let Ok(value) = serde_json::from_str::<Value>(unfenced)
        && value.is_object()
    {
        return Ok(value);
    }
    // The outermost braces.
    if let (Some(start), Some(end)) = (unfenced.find('{'), unfenced.rfind('}'))
        && start < end
        && let Ok(value) = serde_json::from_str::<Value>(&unfenced[start..=end])
        && value.is_object()
    {
        return Ok(value);
    }
    bail!("the answer is not a JSON object")
}

fn strip_fence(text: &str) -> &str {
    let Some(start) = text.find("```") else {
        return text;
    };
    let after = &text[start + 3..];
    // Skip the language tag on the opening line.
    let body = after.split_once('\n').map_or(after, |(_, rest)| rest);
    body.rfind("```").map_or(body, |end| &body[..end]).trim()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide limits: concurrent requests and requests per minute.
struct Limits {
    max_concurrency: usize,
    per_minute: usize,
    state: Mutex<LimitState>,
    changed: Condvar,
}

#[derive(Default)]
struct LimitState {
    active: usize,
    starts: VecDeque<Instant>,
}

struct Permit<'a>(&'a Limits);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).active -= 1;
        self.0.changed.notify_one();
    }
}

impl Limits {
    fn new(max_concurrency: usize, per_minute: u32) -> Self {
        Self {
            max_concurrency: max_concurrency.max(1),
            per_minute: per_minute.max(1) as usize,
            state: Mutex::new(LimitState::default()),
            changed: Condvar::new(),
        }
    }

    /// Wait for a free slot, then count a request start.
    fn enter(&self) -> Permit<'_> {
        let mut state = lock(&self.state);
        loop {
            let now = Instant::now();
            while state
                .starts
                .front()
                .is_some_and(|start| now.duration_since(*start) >= Duration::from_secs(60))
            {
                state.starts.pop_front();
            }
            if state.active < self.max_concurrency && state.starts.len() < self.per_minute {
                state.active += 1;
                state.starts.push_back(now);
                return Permit(self);
            }
            state = if state.active < self.max_concurrency {
                // Waiting for the per-minute window to move.
                let oldest = *state.starts.front().expect("the window is full");
                let wait = (oldest + Duration::from_secs(60)).saturating_duration_since(now);
                self.changed
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0
            } else {
                self.changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            };
        }
    }
}

fn shared_limits(config: &Config) -> Arc<Limits> {
    static LIMITS: Mutex<Option<(String, Arc<Limits>)>> = Mutex::new(None);
    let key = format!(
        "{}|{}|{}|{}",
        config.llm.resolved_base_url(),
        config.llm.api_key_env,
        config.llm.max_concurrency,
        config.llm.requests_per_minute
    );
    let mut slot = lock(&LIMITS);
    if let Some((current, limits)) = slot.as_ref()
        && *current == key
    {
        return limits.clone();
    }
    let limits = Arc::new(Limits::new(
        config.llm.max_concurrency,
        config.llm.requests_per_minute,
    ));
    *slot = Some((key, limits.clone()));
    limits
}

struct Reply {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

/// A configured model endpoint.
pub struct LlmClient {
    pool: Arc<ClientPool>,
    limits: Arc<Limits>,
    endpoint: Url,
    /// `None` when no key is configured: no `Authorization` header is sent.
    authorization: Option<HeaderValue>,
    model: String,
    use_proxy: bool,
    backoff: Duration,
    /// The server rejected `response_format`; stop sending it.
    json_mode_unsupported: AtomicBool,
}

impl LlmClient {
    /// The client for `[llm]`, with the key from `llm.api_key_env` when that
    /// variable is set and not empty.
    pub fn new(config: &Config) -> Result<Self> {
        let key = std::env::var(&config.llm.api_key_env).unwrap_or_default();
        Self::with_key(config, &key, ClientPool::shared(config)?)
    }

    /// Like [`LlmClient::new`] with an explicit key (blank: none) and client pool.
    ///
    /// Without a key no `Authorization` header is sent, which local servers
    /// accept; a hosted provider ([`REQUIRES_KEY`]) is refused up front.
    pub fn with_key(config: &Config, key: &str, pool: Arc<ClientPool>) -> Result<Self> {
        let key_env = config.llm.api_key_env.as_str();
        let model = config.llm.model.trim();
        ensure!(!model.is_empty(), "llm.model must not be blank");
        let endpoint = Url::parse(&format!(
            "{}/chat/completions",
            config.llm.resolved_base_url()
        ))
        .context("llm.base_url is not a valid URL")?;
        let key = key.trim();
        let authorization = if key.is_empty() {
            let host = endpoint.host_str().unwrap_or("").to_ascii_lowercase();
            ensure!(
                !REQUIRES_KEY
                    .iter()
                    .any(|h| host == *h || host.ends_with(&format!(".{h}"))),
                "missing API key: {host} needs one; set the {key_env} environment variable"
            );
            None
        } else {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| anyhow!("invalid characters in {key_env}"))?;
            value.set_sensitive(true);
            Some(value)
        };
        Ok(Self {
            pool,
            limits: shared_limits(config),
            endpoint,
            authorization,
            model: model.to_owned(),
            use_proxy: config.llm.use_proxy,
            backoff: Duration::from_secs(1),
            json_mode_unsupported: AtomicBool::new(false),
        })
    }

    /// Change the first retry delay (it doubles per attempt).
    pub fn with_backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Ask the model. Retries rate limits and server errors.
    pub fn complete(&self, request: &Request<'_>) -> Result<Completion> {
        let json_mode = request.json && !self.json_mode_unsupported.load(Ordering::Relaxed);
        match self.exchange(request, json_mode) {
            Err(error) if json_mode && error.is::<JsonModeRejected>() => {
                self.json_mode_unsupported.store(true, Ordering::Relaxed);
                self.exchange(request, false)
            }
            result => result,
        }
    }

    /// Ask for a JSON object. Fenced or chatty answers are tolerated.
    pub fn complete_json(&self, request: &Request<'_>) -> Result<(Value, Completion)> {
        let request = Request {
            json: true,
            ..*request
        };
        let completion = self.complete(&request)?;
        let value = extract_json(&completion.text)?;
        Ok((value, completion))
    }

    fn exchange(&self, request: &Request<'_>, json_mode: bool) -> Result<Completion> {
        let body = serde_json::to_vec(&chat_body(&self.model, request, json_mode)?)?;
        let mut attempt = 0;
        loop {
            let reply = {
                let _permit = self.limits.enter();
                self.send(&body)?
            };
            let status = reply.status;
            if status.is_success() {
                let text = parse_completion(&reply.body)?;
                return Ok(Completion {
                    text,
                    model: self.model.clone(),
                });
            }
            let retryable = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504);
            if retryable && attempt + 1 < MAX_ATTEMPTS {
                let delay = reply
                    .retry_after
                    .unwrap_or_else(|| self.backoff.saturating_mul(1 << attempt).min(MAX_BACKOFF));
                thread::sleep(delay);
                attempt += 1;
                continue;
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(RateLimited.into());
            }
            if json_mode && matches!(status.as_u16(), 400 | 422) {
                let text = String::from_utf8_lossy(&reply.body).to_ascii_lowercase();
                if text.contains("response_format") || text.contains("json_object") {
                    return Err(JsonModeRejected.into());
                }
            }
            bail!("the LLM provider returned HTTP {}", status.as_u16());
        }
    }

    fn send(&self, body: &[u8]) -> Result<Reply> {
        let owned = body.to_vec();
        self.pool
            .fetch_routed(
                ProxyScope::Llm,
                None,
                self.use_proxy,
                &self.endpoint,
                &|client| {
                    let request = client
                        .post(self.endpoint.clone())
                        .header(CONTENT_TYPE, "application/json")
                        .body(owned.clone());
                    match &self.authorization {
                        Some(value) => request.header(AUTHORIZATION, value.clone()),
                        None => request,
                    }
                },
                &|response| {
                    let status = response.status();
                    let retry_after = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .map(|seconds| Duration::from_secs(seconds).min(MAX_RETRY_AFTER));
                    let mut body = Vec::new();
                    response
                        .take(RESPONSE_LIMIT as u64 + 1)
                        .read_to_end(&mut body)
                        .context("could not read the LLM response")?;
                    ensure!(
                        body.len() <= RESPONSE_LIMIT,
                        "the LLM response is too large"
                    );
                    Ok(Reply {
                        status,
                        retry_after,
                        body,
                    })
                },
                &|reply| match reply.status {
                    StatusCode::TOO_MANY_REQUESTS => Some(Failure::RateLimited),
                    StatusCode::PROXY_AUTHENTICATION_REQUIRED => Some(Failure::Auth),
                    _ => None,
                },
            )
            .context("LLM request failed")
    }
}

#[derive(Debug)]
struct JsonModeRejected;

impl std::fmt::Display for JsonModeRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server rejected response_format")
    }
}

impl std::error::Error for JsonModeRejected {}

#[cfg(test)]
pub(crate) mod testing {
    //! A local chat-completions stub for tests.

    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    use super::*;

    /// One scripted HTTP reply.
    #[derive(Clone)]
    pub(crate) struct Script {
        pub(crate) status: u16,
        pub(crate) headers: Vec<(&'static str, String)>,
        pub(crate) body: String,
    }

    impl Script {
        /// A successful completion whose message is `content`.
        pub(crate) fn chat(content: &str) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": content }
                    }]
                })
                .to_string(),
            }
        }

        pub(crate) fn status(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.to_owned(),
            }
        }

        pub(crate) fn header(mut self, name: &'static str, value: &str) -> Self {
            self.headers.push((name, value.to_owned()));
            self
        }
    }

    pub(crate) struct Stub {
        pub(crate) base_url: String,
        /// Each request as `(authorization header, JSON body)`.
        pub(crate) requests: Arc<Mutex<Vec<(String, Value)>>>,
    }

    /// Serve the scripted replies in order; the last one repeats.
    pub(crate) fn serve(script: Vec<Script>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        thread::spawn(move || {
            let mut index = 0;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                let mut authorization = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("authorization:") {
                        authorization = line["authorization:".len()..].trim().to_owned();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                lock(&seen).push((authorization, json));
                let reply = script[index.min(script.len() - 1)].clone();
                index += 1;
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.body.as_bytes());
                let _ = stream.flush();
            }
        });
        Stub { base_url, requests }
    }

    /// A configuration that talks to `stub`.
    pub(crate) fn config(stub: &Stub) -> Config {
        let mut config = Config::default();
        config.llm.base_url = Some(stub.base_url.clone());
        config.llm.model = "test-model".into();
        config.archive.request_delay_ms = 0;
        config
    }

    pub(crate) fn client(config: &Config) -> LlmClient {
        LlmClient::with_key(config, "sk-test-key", ClientPool::new(config).unwrap())
            .unwrap()
            .with_backoff(Duration::from_millis(5))
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    fn request(prompt: &str) -> Request<'_> {
        Request {
            system: Some("system text"),
            prompt,
            image: None,
            json: true,
            max_tokens: None,
        }
    }

    #[test]
    fn sends_an_authorized_json_request_and_reads_the_answer() {
        let stub = serve(vec![Script::chat(r#"{"a":1}"#)]);
        let client = client(&config(&stub));
        let png = [1u8, 2, 3];
        let (value, completion) = client
            .complete_json(&Request {
                image: Some(Image {
                    mime: "image/png",
                    bytes: &png,
                }),
                ..request("describe")
            })
            .unwrap();
        assert_eq!(value["a"], 1);
        assert_eq!(completion.model, "test-model");
        let requests = lock(&stub.requests);
        let (authorization, body) = &requests[0];
        assert_eq!(authorization, "Bearer sk-test-key");
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["messages"][0]["role"], "system");
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0]["text"], "describe");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AQID");
    }

    #[test]
    fn rate_limits_and_server_errors_are_retried_honoring_retry_after() {
        let stub = serve(vec![
            Script::status(429, "{}").header("Retry-After", "0"),
            Script::status(503, "busy"),
            Script::chat("ok"),
        ]);
        let client = client(&config(&stub));
        let started = Instant::now();
        let completion = client.complete(&request("hi")).unwrap();
        assert_eq!(completion.text, "ok");
        assert_eq!(lock(&stub.requests).len(), 3);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn persistent_rate_limits_become_a_typed_error() {
        let stub = serve(vec![Script::status(429, "{}").header("Retry-After", "0")]);
        let client = client(&config(&stub));
        let error = client.complete(&request("hi")).unwrap_err();
        assert!(error.is::<RateLimited>(), "{error:#}");
        assert_eq!(lock(&stub.requests).len(), MAX_ATTEMPTS);
    }

    #[test]
    fn client_errors_are_not_retried_and_do_not_echo_the_body() {
        let stub = serve(vec![Script::status(401, "secret prompt echo")]);
        let client = client(&config(&stub));
        let error = client.complete(&request("hi")).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("HTTP 401"), "{text}");
        assert!(!text.contains("secret prompt echo") && !text.contains("sk-test-key"));
        assert_eq!(lock(&stub.requests).len(), 1);
    }

    #[test]
    fn a_server_that_rejects_response_format_gets_a_plain_request() {
        let stub = serve(vec![
            Script::status(
                400,
                r#"{"error":{"message":"response_format is not supported"}}"#,
            ),
            Script::chat("```json\n{\"title\":\"x\"}\n```"),
        ]);
        let client = client(&config(&stub));
        let (value, _) = client.complete_json(&request("hi")).unwrap();
        assert_eq!(value["title"], "x");
        {
            let requests = lock(&stub.requests);
            assert_eq!(requests.len(), 2);
            assert!(requests[0].1.get("response_format").is_some());
            assert!(requests[1].1.get("response_format").is_none());
        }
        // The next call does not try it again.
        client.complete_json(&request("again")).unwrap();
        assert!(lock(&stub.requests)[2].1.get("response_format").is_none());
    }

    #[test]
    fn json_is_extracted_from_fences_and_chatter() {
        for (text, ok) in [
            (r#"{"a":1}"#, true),
            ("```json\n{\"a\":1}\n```", true),
            ("```\n{\"a\":1}\n```", true),
            ("Here you go:\n```json\n{\"a\":1}\n```\nHope it helps", true),
            ("Sure! {\"a\":1} done", true),
            ("[1,2]", false),
            ("no json here", false),
            ("", false),
            ("{broken", false),
        ] {
            assert_eq!(extract_json(text).is_ok(), ok, "{text:?}");
        }
    }

    #[test]
    fn completions_are_validated() {
        let ok = |content: Value| json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":content}}]});
        assert_eq!(
            parse_completion(ok(json!("hi")).to_string().as_bytes()).unwrap(),
            "hi"
        );
        for bad in [
            "",
            "not json",
            r#"{"choices":[]}"#,
            r#"{"error":{"message":"x"},"choices":[]}"#,
            r#"{"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"x"}}]}"#,
            r#"{"choices":[{"message":{"role":"assistant","content":null}}]}"#,
            r#"{"choices":[{"message":{"role":"assistant","content":"x","refusal":"no"}}]}"#,
        ] {
            assert!(parse_completion(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_key_is_required_and_never_printed() {
        let mut config = Config::default();
        config.llm.api_key_env = "YANDEX_TEST_LLM_KEY_THAT_IS_NOT_SET".into();
        let error = LlmClient::new(&config).err().unwrap().to_string();
        assert!(error.contains("missing API key"), "{error}");
        assert!(
            error.contains("YANDEX_TEST_LLM_KEY_THAT_IS_NOT_SET"),
            "{error}"
        );
        let pool = ClientPool::new(&config).unwrap();
        assert!(LlmClient::with_key(&config, "bad\nkey", pool.clone()).is_err());
        let client = LlmClient::with_key(&config, "sk-secret", pool).unwrap();
        assert!(!format!("{:?}", client.authorization).contains("sk-secret"));
    }

    #[test]
    fn hosted_providers_need_a_key_but_other_servers_do_not() {
        let pool = |c: &Config| ClientPool::new(c).unwrap();
        for url in [
            "https://api.openai.com/v1",
            "https://openrouter.ai/api/v1",
            "https://eu.api.openai.com/v1/",
        ] {
            let mut config = Config::default();
            config.llm.base_url = Some(url.into());
            for key in ["", "  "] {
                let error = LlmClient::with_key(&config, key, pool(&config))
                    .err()
                    .unwrap()
                    .to_string();
                assert!(error.contains("missing API key"), "{url}: {error}");
            }
            LlmClient::with_key(&config, "sk-x", pool(&config)).unwrap();
        }
        for url in [
            "http://127.0.0.1:11434/v1",
            "https://llm.internal.example/v1",
        ] {
            let mut config = Config::default();
            config.llm.base_url = Some(url.into());
            LlmClient::with_key(&config, "", pool(&config)).unwrap();
        }
    }

    #[test]
    fn without_a_key_no_authorization_header_is_sent() {
        let stub = serve(vec![Script::chat("hi")]);
        let config = config(&stub);
        let client = LlmClient::with_key(&config, "", ClientPool::new(&config).unwrap()).unwrap();
        let answer = client.complete(&request("hello")).unwrap();
        assert_eq!(answer.text, "hi");
        let requests = lock(&stub.requests);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "", "no Authorization header");
    }

    #[test]
    fn the_limiter_caps_concurrency_and_the_request_rate() {
        let limits = Arc::new(Limits::new(2, 1000));
        let a = limits.enter();
        let _b = limits.enter();
        let waiting = {
            let limits = limits.clone();
            thread::spawn(move || {
                let started = Instant::now();
                let _permit = limits.enter();
                started.elapsed()
            })
        };
        thread::sleep(Duration::from_millis(100));
        drop(a);
        assert!(waiting.join().unwrap() >= Duration::from_millis(80));

        let limits = Limits::new(8, 2);
        drop(limits.enter());
        drop(limits.enter());
        assert_eq!(lock(&limits.state).starts.len(), 2);
        // A third start would wait for the minute window: do not wait here.
        assert!(lock(&limits.state).starts.len() >= limits.per_minute);
    }

    #[test]
    fn body_requires_a_supported_image() {
        let bad = Request {
            image: Some(Image {
                mime: "image/svg+xml",
                bytes: &[0],
            }),
            ..request("x")
        };
        assert!(chat_body("m", &bad, true).is_err());
        let empty = Request {
            image: Some(Image {
                mime: "image/png",
                bytes: &[],
            }),
            ..request("x")
        };
        assert!(chat_body("m", &empty, true).is_err());
    }
}

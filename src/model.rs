use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    ChatCompletions,
    Responses,
    Anthropic,
}

const RESPONSE_LIMIT: usize = 2 * 1024 * 1024;
pub(crate) const DEFAULT_MODEL_TIMEOUT: u64 = 180;

pub(crate) fn validate_model_timeout(seconds: u64) -> Result<(), String> {
    if !(1..=900).contains(&seconds) {
        return Err("model_timeout must be 1..900 seconds".into());
    }
    Ok(())
}

const FALSE_VALUE: Value = Value::Bool(false);

#[derive(serde::Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: &'a [Value],
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [Value]>,
}

#[derive(serde::Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    input: &'a [ResponsesInputItem<'a>],
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ResponsesTool<'a>]>,
}

#[derive(serde::Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    messages: &'a [AnthropicTurn<'a>],
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a [AnthropicTextBlock<'a>]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [AnthropicTool<'a>]>,
}

#[derive(serde::Serialize)]
struct ResponsesTool<'a> {
    r#type: &'static str,
    name: &'a str,
    parameters: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a Value>,
    strict: &'a Value,
}

#[derive(serde::Serialize)]
struct AnthropicTool<'a> {
    name: &'a str,
    input_schema: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<&'a Value>,
}

pub(crate) struct PreparedTools<'a>(PreparedToolsKind<'a>);

enum PreparedToolsKind<'a> {
    ChatCompletions(&'a [Value]),
    Responses(Vec<ResponsesTool<'a>>),
    Anthropic(Vec<AnthropicTool<'a>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValidatedEntry {
    Unvalidated,
    ValidatedNonTool,
    ValidatedTool,
}

/// Per-run validation state for append-only transcripts in `agent::run`.
/// Tracks which historical indices have already passed replay validation and
/// allows resetting `"tool"` entries when compaction mutates them in place.
pub(crate) struct RequestSession {
    validated: Vec<ValidatedEntry>,
}

impl RequestSession {
    pub(crate) fn new() -> Self {
        Self {
            validated: Vec::new(),
        }
    }

    pub(crate) fn invalidate_tool_results(&mut self) {
        for entry in &mut self.validated {
            if *entry == ValidatedEntry::ValidatedTool {
                *entry = ValidatedEntry::Unvalidated;
            }
        }
    }

    fn is_validated(&self, index: usize) -> bool {
        self.validated
            .get(index)
            .is_some_and(|entry| *entry != ValidatedEntry::Unvalidated)
    }

    fn mark_validated(&mut self, messages: &[Value]) {
        self.validated
            .resize(messages.len(), ValidatedEntry::Unvalidated);
        for (entry, message) in self.validated.iter_mut().zip(messages.iter()) {
            if *entry == ValidatedEntry::Unvalidated {
                *entry = if message.get("role").and_then(Value::as_str) == Some("tool") {
                    ValidatedEntry::ValidatedTool
                } else {
                    ValidatedEntry::ValidatedNonTool
                };
            }
        }
    }
}

// Cap the wire request during single-pass serialization before any network call.
struct RequestBuffer(Vec<u8>);
impl std::io::Write for RequestBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > 4 * 1024 * 1024 {
            return Err(std::io::Error::other("request limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn bounded_json(value: &impl serde::Serialize) -> Result<Vec<u8>, String> {
    let mut body = RequestBuffer(Vec::with_capacity(4096));
    serde_json::to_writer(&mut body, value)
        .map_err(|_| "model request exceeds 4 MiB limit".to_string())?;
    Ok(body.0)
}

#[derive(Clone)]
pub struct ChatClient {
    agent: ureq::Agent,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    protocol: Protocol,
    request_budget: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    timeout_seconds: u64,
    retries: usize,
    max_output_tokens: u32,
    recover_truncation: bool,
}

pub(crate) const DEFAULT_RETRIES: usize = 3;
pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;
/// Marker on an assistant message whose output hit the token ceiling. Stripped
/// before replay; the agent loop turns it into a continuation request.
pub(crate) const TRUNCATED: &str = "_truncated";

pub(crate) fn validate_max_output_tokens(tokens: u32) -> Result<(), String> {
    if !(256..=131072).contains(&tokens) {
        return Err("max_output_tokens must be 256..131072".into());
    }
    Ok(())
}
const MAX_RETRIES: usize = 8;
const RETRY_AFTER_CAP: std::time::Duration = std::time::Duration::from_secs(30);
const ERROR_BODY_LIMIT: usize = 2048;

pub(crate) fn validate_retries(retries: usize) -> Result<(), String> {
    if retries > MAX_RETRIES {
        return Err("model_retries must be 0..8".into());
    }
    Ok(())
}

/// One failed attempt. `retry_after` is Some only for transient failures
/// (408/429/5xx, DNS, connection failures, resets); deadlines and 4xx are final.
struct Failure {
    message: String,
    retry_after: Option<std::time::Duration>,
}
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            retry_after: None,
        }
    }
}
impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::from(message.to_string())
    }
}

fn backoff(attempt: usize) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << attempt.saturating_sub(1).min(3))
}

/// Structured provider error detail for the audit: only `error.code`,
/// `error.type` and `error.message` (or a plain `error` string) from a JSON
/// body, with URLs and token-like strings scrubbed. Raw bodies are never
/// surfaced, since proxies and providers may echo credentials or signed URLs.
fn error_detail(response: ureq::Response, api_key: Option<&str>) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(ERROR_BODY_LIMIT as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    let error = body.get("error")?;
    let fields: Vec<String> = match error {
        Value::String(s) => vec![scrub(s, api_key)],
        Value::Object(map) => ["code", "type", "message"]
            .iter()
            .filter_map(|k| {
                map.get(*k)
                    .and_then(Value::as_str)
                    .map(|v| format!("{k}={}", scrub(v, api_key)))
            })
            .collect(),
        _ => return None,
    };
    let detail = fields.join(" ");
    (!detail.is_empty()).then(|| detail.chars().take(512).collect())
}

fn scrub(text: &str, api_key: Option<&str>) -> String {
    let input: std::borrow::Cow<'_, str> = if let Some(key) = api_key {
        let mut current = text.to_string();
        if !key.is_empty() {
            current = current.replace(key, "[redacted]");
        }
        let trimmed = key.trim();
        if !trimmed.is_empty() && trimmed != key {
            current = current.replace(trimmed, "[redacted]");
        }
        std::borrow::Cow::Owned(current)
    } else {
        std::borrow::Cow::Borrowed(text)
    };

    let mut out = Vec::new();
    let mut after_bearer = false;
    for word in input.split_whitespace() {
        out.push(scrub_word(word, &mut after_bearer));
    }
    out.join(" ")
}

fn scrub_word(word: &str, after_bearer: &mut bool) -> String {
    let mut result = String::with_capacity(word.len());
    let mut rest = word;
    while let Some(sep) = rest.find("://") {
        let bytes = rest.as_bytes();
        let mut url_start = sep;
        while url_start > 0 {
            let b = bytes[url_start - 1];
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                url_start -= 1;
            } else {
                break;
            }
        }
        let mut url_end = sep + 3;
        while url_end < bytes.len() {
            let b = bytes[url_end];
            if matches!(
                b,
                b'\'' | b'"' | b'<' | b'>' | b'(' | b')' | b'[' | b']' | b'{' | b'}'
            ) {
                break;
            }
            url_end += 1;
        }
        while url_end > sep + 3 && matches!(bytes[url_end - 1], b',' | b';' | b'.' | b':') {
            url_end -= 1;
        }
        scrub_non_url_segment(&rest[..url_start], &mut result, after_bearer);
        result.push_str("[url]");
        *after_bearer = false;
        rest = &rest[url_end..];
    }
    scrub_non_url_segment(rest, &mut result, after_bearer);
    result
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'-')
}

fn scrub_non_url_segment(segment: &str, out: &mut String, after_bearer: &mut bool) {
    let bytes = segment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !is_token_byte(bytes[i]) {
            let ch = segment[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_byte(bytes[i]) {
            i += 1;
        }
        // Include trailing base64 '=' / '==' padding when followed by a delimiter or end,
        // while keeping key=value '=' as a delimiter.
        let mut eq_end = i;
        while eq_end < bytes.len() && bytes[eq_end] == b'=' {
            eq_end += 1;
        }
        if eq_end > i && eq_end - i <= 2 && (eq_end == bytes.len() || !is_token_byte(bytes[eq_end]))
        {
            i = eq_end;
        }
        // Preserve trailing sentence punctuation '.' outside the token span.
        let mut span_end = i;
        while span_end > start && bytes[span_end - 1] == b'.' {
            span_end -= 1;
        }
        if span_end == start {
            out.push_str(&segment[start..i]);
            continue;
        }
        let span = &segment[start..span_end];
        let trailing_dots = &segment[span_end..i];
        let redact = is_secret_token(span) || (*after_bearer && is_bearer_secret(span));
        if redact {
            out.push_str("[redacted]");
            *after_bearer = false;
        } else {
            out.push_str(span);
            *after_bearer = span.eq_ignore_ascii_case("bearer") && trailing_dots.is_empty();
        }
        out.push_str(trailing_dots);
    }
}

fn is_bearer_secret(span: &str) -> bool {
    span.len() >= 6
        && (span.len() >= 16
            || span.bytes().any(|b| {
                b.is_ascii_digit()
                    || b.is_ascii_uppercase()
                    || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
            }))
}

fn is_secret_token(span: &str) -> bool {
    // Known credential prefixes.
    const SHORT_PREFIXES: &[&str] = &[
        "sk-", "sk_", "pk-", "pk_", "rk-", "rk_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "eyJ",
        "AIza", "xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-",
    ];
    if SHORT_PREFIXES
        .iter()
        .any(|prefix| span.starts_with(prefix) && span.len() >= prefix.len() + 3)
    {
        return true;
    }
    const MEDIUM_PREFIXES: &[&str] = &["github_pat_", "hf_", "glpat-", "npm_", "whsec_"];
    if MEDIUM_PREFIXES
        .iter()
        .any(|prefix| span.starts_with(prefix) && span.len() >= prefix.len() + 6)
    {
        return true;
    }
    if (span.starts_with("AKIA") || span.starts_with("ASIA"))
        && span.len() >= 16
        && span
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }

    let has_digit = span.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = span.bytes().any(|b| b.is_ascii_alphabetic());
    let has_upper = span.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = span.bytes().any(|b| b.is_ascii_lowercase());
    let has_b64_punct = span.contains('+') || span.ends_with('=');

    // Base64-like tokens with '+' or trailing '=' padding.
    if span.len() >= 16 && has_alpha && has_b64_punct {
        return true;
    }

    // Preserve lowercase API paths like `/v1/chat/completions`.
    if span.starts_with('/') && !has_b64_punct && !has_upper {
        return false;
    }

    if span.len() >= 20 {
        // Classic mixed alphanumeric tokens (including URL-safe base64 and JWTs).
        if has_digit && has_alpha {
            return true;
        }
        // Uninterrupted all-alphabetic keys (lowercase, uppercase, or mixed-case).
        if span.bytes().all(|b| b.is_ascii_alphabetic()) {
            return true;
        }
        // Mixed-case token spans with separators (e.g., base64 with '/' or hyphenated keys).
        if has_upper
            && has_lower
            && span
                .bytes()
                .any(|b| matches!(b, b'-' | b'_' | b'.' | b'/' | b'+'))
        {
            return true;
        }
    }

    // Long pure hex or numeric secrets (e.g., 32+ char hex keys).
    span.len() >= 32 && span.bytes().all(|b| b.is_ascii_hexdigit())
}
impl ChatClient {
    pub fn new(endpoint: &str, model: &str, api_key: Option<String>) -> Result<Self, String> {
        Self::with_protocol(endpoint, model, api_key, Protocol::ChatCompletions)
    }
    pub fn with_protocol(
        endpoint: &str,
        model: &str,
        api_key: Option<String>,
        protocol: Protocol,
    ) -> Result<Self, String> {
        Self::with_protocol_timeout(endpoint, model, api_key, protocol, DEFAULT_MODEL_TIMEOUT)
    }
    /// Whole-request deadline, including response reads; never an automatic retry.
    pub fn with_protocol_timeout(
        endpoint: &str,
        model: &str,
        api_key: Option<String>,
        protocol: Protocol,
        timeout_seconds: u64,
    ) -> Result<Self, String> {
        validate_model_timeout(timeout_seconds)?;
        if model.trim().is_empty() || model.len() > 256 {
            return Err("invalid model name".into());
        }
        if endpoint
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return Err("invalid model endpoint".into());
        }
        if api_key
            .as_ref()
            .is_some_and(|key| key.is_empty() || !key.bytes().all(|b| (33..=126).contains(&b)))
        {
            return Err("invalid API key format".into());
        }
        let parsed = ureq::post(endpoint)
            .request_url()
            .map_err(|_| "invalid model endpoint".to_string())?;
        let mut url = parsed.as_url().clone();
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err("endpoint credentials and fragments are forbidden".into());
        }
        let host = url.host_str().ok_or("endpoint has no host")?;
        if url.scheme() == "http" {
            if host == "localhost" {
                // Pin localhost to a literal loopback address, rather than trusting DNS.
                url.set_host(Some("127.0.0.1"))
                    .map_err(|_| "invalid endpoint host")?;
            } else if !host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
            {
                return Err("HTTP requires a literal loopback address or localhost".into());
            }
        } else if url.scheme() != "https" {
            return Err("endpoint must use HTTPS or loopback HTTP".into());
        }
        Ok(Self {
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .try_proxy_from_env(false)
                // Non-streaming local inference can take over a minute to generate
                // a complete tool call. Keep a bounded whole-response deadline,
                // including reads. OS DNS lookup is not interruptible by ureq.
                .timeout(std::time::Duration::from_secs(timeout_seconds))
                .build(),
            endpoint: url.to_string(),
            model: model.into(),
            api_key,
            protocol,
            request_budget: None,
            timeout_seconds,
            // The raw client never retries; the job opts in via with_retries.
            retries: 0,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            recover_truncation: false,
        })
    }
    /// Bounded retries for transient failures only; each attempt is one
    /// request against the shared call budget. Zero disables retrying.
    pub fn with_retries(mut self, retries: usize) -> Result<Self, String> {
        validate_retries(retries)?;
        self.retries = retries;
        Ok(self)
    }
    pub fn with_max_output_tokens(mut self, tokens: u32) -> Result<Self, String> {
        validate_max_output_tokens(tokens)?;
        self.max_output_tokens = tokens;
        Ok(self)
    }
    /// Return a response cut at the output ceiling as a `_truncated` assistant
    /// message (text kept, partial tool calls dropped) instead of an error.
    /// Only a caller that continues the conversation, like the agent loop,
    /// should enable this; the raw client stays strict.
    pub fn with_truncation_recovery(mut self) -> Self {
        self.recover_truncation = true;
        self
    }
    /// Install a run-wide attempted-request limit before cloning the client.
    /// Clones share the remaining counter; failed requests are not refunded.
    pub fn with_request_limit(mut self, limit: usize) -> Result<Self, String> {
        if !(1..=1024).contains(&limit) {
            return Err("autonomy.max_model_calls must be 1..1024".into());
        }
        self.request_budget = Some(std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
            limit,
        )));
        Ok(self)
    }
    pub(crate) fn prepare_tools<'a>(
        &self,
        tools: &'a [Value],
    ) -> Result<PreparedTools<'a>, String> {
        translate_tools(tools, self.protocol)
    }
    pub fn complete(&self, messages: &[Value], tools: &[Value]) -> Result<Value, String> {
        let prepared = self.prepare_tools(tools)?;
        self.complete_inner(messages, &prepared, None)
    }
    pub(crate) fn complete_prepared(
        &self,
        messages: &[Value],
        tools: &PreparedTools<'_>,
        session: &mut RequestSession,
    ) -> Result<Value, String> {
        self.complete_inner(messages, tools, Some(session))
    }
    fn serialize_request(
        &self,
        messages: &[Value],
        tools: &PreparedTools<'_>,
        mut session: Option<&mut RequestSession>,
    ) -> Result<Vec<u8>, String> {
        if let Some(session) = session.as_deref_mut() {
            if messages.len() < session.validated.len() {
                session.validated.clear();
            }
        }
        let body = match (self.protocol, &tools.0) {
            (Protocol::ChatCompletions, PreparedToolsKind::ChatCompletions(tools)) => {
                bounded_json(&ChatCompletionsRequest {
                    model: &self.model,
                    messages,
                    stream: false,
                    tools: (!tools.is_empty()).then_some(*tools),
                })?
            }
            (Protocol::Responses, PreparedToolsKind::Responses(tools)) => {
                let input = responses_input(messages, session.as_deref())?;
                bounded_json(&ResponsesRequest {
                    model: &self.model,
                    input: &input,
                    stream: true,
                    store: false,
                    tools: (!tools.is_empty()).then_some(tools.as_slice()),
                })?
            }
            (Protocol::Anthropic, PreparedToolsKind::Anthropic(tools)) => {
                let (system, turns) = anthropic_input(messages, session.as_deref())?;
                bounded_json(&AnthropicRequest {
                    model: &self.model,
                    messages: &turns,
                    max_tokens: self.max_output_tokens,
                    stream: false,
                    system: (!system.is_empty()).then_some(system.as_slice()),
                    tools: (!tools.is_empty()).then_some(tools.as_slice()),
                })?
            }
            _ => return Err("prepared tools do not match client protocol".into()),
        };
        if let Some(session) = session {
            session.mark_validated(messages);
        }
        Ok(body)
    }
    fn complete_inner(
        &self,
        messages: &[Value],
        tools: &PreparedTools<'_>,
        session: Option<&mut RequestSession>,
    ) -> Result<Value, String> {
        let mut request = self.agent.post(&self.endpoint);
        if let Some(key) = &self.api_key {
            request = match self.protocol {
                Protocol::Anthropic => request.set("x-api-key", key),
                _ => request.set("Authorization", &format!("Bearer {key}")),
            };
        }
        if self.protocol == Protocol::Anthropic {
            request = request.set("anthropic-version", "2023-06-01");
        }
        let body = self.serialize_request(messages, tools, session)?;
        let protocol = self.protocol;
        let budget = self.request_budget.clone();
        let (retries, timeout_seconds) = (self.retries, self.timeout_seconds);
        let recover_truncation = self.recover_truncation;
        let api_key = self.api_key.clone();
        interruptible(move || {
            let mut attempt = 0;
            loop {
                attempt += 1;
                crate::cancel::check()?;
                if let Some(budget) = &budget {
                    use std::sync::atomic::Ordering;
                    let mut left = budget.load(Ordering::Relaxed);
                    loop {
                        let next = left
                            .checked_sub(1)
                            .ok_or("autonomy model-call budget exhausted")?;
                        match budget.compare_exchange_weak(
                            left,
                            next,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(observed) => left = observed,
                        }
                    }
                }
                let failure = match exchange(
                    request.clone(),
                    &body,
                    protocol,
                    timeout_seconds,
                    api_key.as_deref(),
                ) {
                    Ok(message)
                        if !recover_truncation
                            && message.get(TRUNCATED) == Some(&Value::Bool(true)) =>
                    {
                        return Err("model output truncated at the output token limit".into())
                    }
                    Ok(message) => return Ok(message),
                    Err(failure) => failure,
                };
                match failure.retry_after {
                    Some(delay) if attempt <= retries => {
                        let until = std::time::Instant::now() + delay;
                        while std::time::Instant::now() < until {
                            crate::cancel::check()?;
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                    _ if attempt > 1 => {
                        return Err(format!("{} (after {attempt} attempts)", failure.message))
                    }
                    _ => return Err(failure.message),
                }
            }
        })
    }
}

/// Send and parse one request on a helper thread so a cancellation signal is
/// honored while the socket read blocks (a blocking read restarts after EINTR).
/// An abandoned request stays bounded by the agent's whole-request deadline.
fn interruptible(
    perform: impl FnOnce() -> Result<Value, String> + Send + 'static,
) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("model-request".into())
        .spawn(move || {
            let _ = tx.send(perform());
        });
    if spawned.is_err() {
        return Err("cannot start model request thread".into());
    }
    loop {
        crate::cancel::check()?;
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("model request thread ended without a result".into())
            }
        }
    }
}

fn exchange(
    request: ureq::Request,
    body: &[u8],
    protocol: Protocol,
    timeout_seconds: u64,
    api_key: Option<&str>,
) -> Result<Value, Failure> {
    let response = request
        .set("Content-Type", "application/json")
        .send_bytes(body)
        .map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                let retry_after = matches!(status, 408 | 429 | 500 | 502 | 503 | 504).then(|| {
                    response
                        .header("Retry-After")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(std::time::Duration::from_secs)
                        .map(|d| d.min(RETRY_AFTER_CAP))
                        .unwrap_or_else(|| backoff(1))
                });
                let message = match error_detail(response, api_key) {
                    Some(detail) => format!("model request failed: HTTP {status}: {detail}"),
                    None => format!("model request failed: HTTP {status}"),
                };
                Failure {
                    message,
                    retry_after,
                }
            }
            ureq::Error::Transport(error) => {
                use std::error::Error;
                let io_kind = error
                    .source()
                    .and_then(|s| s.downcast_ref::<std::io::Error>())
                    .map(std::io::Error::kind);
                let detail = error.message().unwrap_or("").to_ascii_lowercase();
                let timed_out = matches!(
                    io_kind,
                    Some(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
                ) || detail.contains("timed out")
                    || detail.contains("timeout");
                if timed_out {
                    return Failure::from(format!(
                        "model request timed out after {timeout_seconds}s"
                    ));
                }
                let transient = matches!(
                    error.kind(),
                    ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::Io
                );
                Failure {
                    message: format!(
                        "model request failed: {}{}",
                        error.kind(),
                        error
                            .message()
                            .map(|m| format!(": {}", scrub(m, api_key)))
                            .unwrap_or_default()
                    ),
                    retry_after: transient.then(|| backoff(1)),
                }
            }
        })?;
    if response.status() != 200 {
        return Err("model returned a non-success status".into());
    }
    use std::io::Read;
    if protocol == Protocol::Responses {
        if response.header("Content-Type").is_none_or(|v| {
            !v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        }) {
            return Err("expected Responses event stream".into());
        }
        return responses_stream(response.into_reader()).map_err(Failure::from);
    }
    let mut bytes = Vec::with_capacity(4096);
    response
        .into_reader()
        .take((RESPONSE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::from("failed to read model response"))?;
    if bytes.len() > RESPONSE_LIMIT {
        return Err("model response exceeds 2 MiB limit".into());
    }
    let body: Value =
        serde_json::from_slice(&bytes).map_err(|_| Failure::from("invalid model JSON"))?;
    match protocol {
        Protocol::Anthropic => anthropic_output(&body),
        _ => chat_message(body),
    }
    .map_err(Failure::from)
}

/// Normalized provider usage, attached to the assistant message under `_usage`
/// and removed by the agent loop before the message enters the transcript.
pub(crate) const USAGE: &str = "_usage";
fn attach_usage(mut message: Value, usage: Option<&Value>, input: &str, output: &str) -> Value {
    if let Some(usage) = usage {
        if let (Some(i), Some(o)) = (usage[input].as_u64(), usage[output].as_u64()) {
            message[USAGE] = json!({"input_tokens":i,"output_tokens":o});
        }
    }
    message
}

fn chat_message(mut body: Value) -> Result<Value, String> {
    let usage = body.get_mut("usage").map(Value::take);
    let message = chat_message_inner(body)?;
    Ok(attach_usage(
        message,
        usage.as_ref(),
        "prompt_tokens",
        "completion_tokens",
    ))
}

fn chat_message_inner(mut body: Value) -> Result<Value, String> {
    let choices = body
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .filter(|c| c.len() == 1)
        .ok_or("expected exactly one model choice")?;
    let choice = &mut choices[0];
    let message = choice.get("message").ok_or("missing assistant message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return Err("expected assistant role".into());
    }
    if message.get("function_call").is_some_and(|c| !c.is_null()) {
        return Err("legacy function_call is unsupported; use tool_calls".into());
    }
    let content = message.get("content");
    if content.is_some_and(|c| !c.is_null() && !c.is_string()) {
        return Err("assistant content must be text or null".into());
    }
    let calls = match message.get("tool_calls") {
        None | Some(Value::Null) => None,
        Some(Value::Array(calls)) => Some(calls),
        _ => return Err("tool_calls must be an array".into()),
    };
    // A response cut at the output ceiling is recoverable: keep its text, drop
    // any half-written tool calls, and let the loop ask for a continuation.
    if choice.get("finish_reason").is_some_and(|r| r == "length") {
        return Ok(truncated(content.and_then(Value::as_str).unwrap_or("")));
    }
    if calls.is_none_or(|c| c.is_empty())
        && content
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err("assistant response has neither tools nor nonempty text".into());
    }
    if let Some(reason) = choice.get("finish_reason") {
        let expected = if calls.is_some_and(|c| !c.is_empty()) {
            "tool_calls"
        } else {
            "stop"
        };
        if reason != expected {
            return Err("finish reason contradicts assistant message".into());
        }
    }
    choice
        .get_mut("message")
        .map(Value::take)
        .ok_or_else(|| "missing assistant message".into())
}

#[derive(serde::Serialize)]
struct AnthropicTextBlock<'a> {
    r#type: &'static str,
    text: &'a str,
}

#[derive(serde::Serialize)]
struct AnthropicTurn<'a> {
    role: &'static str,
    content: Vec<AnthropicBlock<'a>>,
}

enum AnthropicToolInput<'a> {
    Borrowed(&'a Value),
    Owned(Value),
}
impl serde::Serialize for AnthropicToolInput<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Borrowed(v) => v.serialize(serializer),
            Self::Owned(v) => v.serialize(serializer),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicBlock<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: AnthropicToolInput<'a>,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: &'a str,
    },
}

struct MatchBytes<'a> {
    expected: &'a [u8],
    pos: usize,
}
impl std::io::Write for MatchBytes<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self.pos.saturating_add(buf.len());
        if end > self.expected.len() || &self.expected[self.pos..end] != buf {
            return Err(std::io::Error::other("mismatch"));
        }
        self.pos = end;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_matches_str(value: &Value, expected: &str) -> bool {
    let mut matcher = MatchBytes {
        expected: expected.as_bytes(),
        pos: 0,
    };
    serde_json::to_writer(&mut matcher, value).is_ok() && matcher.pos == matcher.expected.len()
}

fn tool_call_matches(
    call: &Value,
    expected_id: &str,
    expected_name: &str,
    args_matches: impl FnOnce(&str) -> bool,
) -> bool {
    let Some(obj) = call.as_object() else {
        return false;
    };
    if obj.len() != 3
        || obj.get("type").and_then(Value::as_str) != Some("function")
        || obj.get("id").and_then(Value::as_str) != Some(expected_id)
    {
        return false;
    }
    let Some(func) = obj.get("function").and_then(Value::as_object) else {
        return false;
    };
    if func.len() != 2 || func.get("name").and_then(Value::as_str) != Some(expected_name) {
        return false;
    }
    func.get("arguments")
        .and_then(Value::as_str)
        .is_some_and(args_matches)
}

fn anthropic_replay_blocks<'a>(
    message: &'a Value,
    original: &'a Value,
    validated: bool,
    out: &mut Vec<AnthropicBlock<'a>>,
) -> Result<(), String> {
    let blocks = original.as_array().ok_or("malformed protocol array")?;
    if validated {
        for block in blocks {
            match text(block, "type")? {
                "text" => out.push(AnthropicBlock::Text {
                    text: text(block, "text")?,
                }),
                "tool_use" => {
                    let input = block
                        .get("input")
                        .filter(|v| v.is_object())
                        .ok_or("tool input must be an object")?;
                    out.push(AnthropicBlock::ToolUse {
                        id: text(block, "id")?,
                        name: text(block, "name")?,
                        input: AnthropicToolInput::Borrowed(input),
                    });
                }
                _ => return Err("unsupported Anthropic content capability".into()),
            }
        }
        return Ok(());
    }
    let expected_content = message.get("content").and_then(Value::as_str);
    let expected_calls = message.get("tool_calls").and_then(Value::as_array);
    let mut content_pos = 0usize;
    let mut content_matches = expected_content.is_some();
    let mut has_non_whitespace = false;
    let mut call_index = 0usize;
    let mut calls_match = expected_calls.is_some();
    for block in blocks {
        match text(block, "type")? {
            "text" => {
                let value = text(block, "text")?;
                has_non_whitespace |= !value.trim().is_empty();
                if let Some(expected) = expected_content {
                    if content_matches && expected[content_pos..].starts_with(value) {
                        content_pos += value.len();
                    } else {
                        content_matches = false;
                    }
                }
                out.push(AnthropicBlock::Text { text: value });
            }
            "tool_use" => {
                let input = block
                    .get("input")
                    .filter(|v| v.is_object())
                    .ok_or("tool input must be an object")?;
                let id = text(block, "id")?;
                let name = text(block, "name")?;
                if calls_match {
                    calls_match = expected_calls
                        .and_then(|calls| calls.get(call_index))
                        .is_some_and(|call| {
                            tool_call_matches(call, id, name, |args| json_matches_str(input, args))
                        });
                }
                call_index += 1;
                out.push(AnthropicBlock::ToolUse {
                    id,
                    name,
                    input: AnthropicToolInput::Borrowed(input),
                });
            }
            // Extended thinking / server-side tools need additional replay semantics.
            _ => return Err("unsupported Anthropic content capability".into()),
        }
    }
    if call_index == 0 && !has_non_whitespace {
        return Err("assistant response has neither tools nor nonempty text".into());
    }
    let content_ok =
        content_matches && expected_content.is_some_and(|expected| content_pos == expected.len());
    let calls_ok = calls_match && expected_calls.is_some_and(|calls| calls.len() == call_index);
    if !content_ok || !calls_ok {
        return Err("Anthropic replay does not match assistant message".into());
    }
    Ok(())
}

fn anthropic_input<'a>(
    messages: &'a [Value],
    session: Option<&RequestSession>,
) -> Result<(Vec<AnthropicTextBlock<'a>>, Vec<AnthropicTurn<'a>>), String> {
    let mut system = Vec::new();
    let mut turns: Vec<AnthropicTurn<'a>> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let role = text(message, "role")?;
        if role == "system" {
            if !turns.is_empty() {
                return Err("Anthropic system messages must precede conversation".into());
            }
            system.push(AnthropicTextBlock {
                r#type: "text",
                text: text(message, "content")?,
            });
            continue;
        }
        let target_role = match role {
            "tool" | "user" => "user",
            "assistant" => "assistant",
            _ => return Err("unsupported Anthropic message role".into()),
        };
        if turns.last().is_none_or(|turn| turn.role != target_role) {
            turns.push(AnthropicTurn {
                role: target_role,
                content: Vec::new(),
            });
        }
        let out = &mut turns.last_mut().expect("turn just ensured").content;
        match role {
            "tool" => {
                out.push(AnthropicBlock::ToolResult {
                    tool_use_id: text(message, "tool_call_id")?,
                    content: text(message, "content")?,
                });
            }
            "user" => {
                out.push(AnthropicBlock::Text {
                    text: text(message, "content")?,
                });
            }
            "assistant" => {
                if let Some(original) = message.get("_anthropic_content") {
                    let validated = session.is_some_and(|s| s.is_validated(index));
                    anthropic_replay_blocks(message, original, validated, out)?;
                } else {
                    if let Some(content) = message.get("content").filter(|v| !v.is_null()) {
                        let content = content.as_str().ok_or("unsupported assistant content")?;
                        if !content.is_empty() {
                            out.push(AnthropicBlock::Text { text: content });
                        }
                    }
                    if let Some(calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
                        for call in calls.as_array().ok_or("invalid tool calls")? {
                            if call["type"] != "function" {
                                return Err("unsupported tool call type".into());
                            }
                            let args: Value =
                                serde_json::from_str(text(&call["function"], "arguments")?)
                                    .map_err(|_| "invalid tool arguments")?;
                            if !args.is_object() {
                                return Err("tool arguments must be an object".into());
                            }
                            out.push(AnthropicBlock::ToolUse {
                                id: text(call, "id")?,
                                name: text(&call["function"], "name")?,
                                input: AnthropicToolInput::Owned(args),
                            });
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok((system, turns))
}

fn anthropic_output(body: &Value) -> Result<Value, String> {
    if body["type"] != "message" || body["role"] != "assistant" {
        return Err("invalid Anthropic message".into());
    }
    let mut content = String::new();
    let mut calls = Vec::new();
    let mut replay = Vec::new();
    for block in array(body, "content")? {
        match text(block, "type")? {
            "text" => {
                let value = text(block, "text")?;
                content.push_str(value);
                replay.push(json!({"type":"text","text":value}));
            }
            "tool_use" => {
                if !block["input"].is_object() {
                    return Err("tool input must be an object".into());
                }
                calls.push(json!({"type":"function","id":text(block,"id")?,"function":{"name":text(block,"name")?,"arguments":block["input"].to_string()}}));
                replay.push(json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":block["input"]}));
            }
            // Extended thinking / server-side tools need additional replay semantics.
            _ => return Err("unsupported Anthropic content capability".into()),
        }
    }
    if body["stop_reason"] == "max_tokens" {
        return Ok(truncated(&content));
    }
    if body["stop_reason"] == "model_context_window_exceeded" {
        return Err("model context window exceeded".into());
    }
    let expected = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    if body["stop_reason"] != expected {
        return Err("incomplete or unsupported Anthropic stop reason".into());
    }
    let message = chat_message(
        json!({"choices":[{"message":{"role":"assistant","content":content,"tool_calls":calls,"_anthropic_content":replay}}]}),
    )?;
    Ok(attach_usage(
        message,
        body.get("usage"),
        "input_tokens",
        "output_tokens",
    ))
}

fn truncated(content: &str) -> Value {
    json!({"role":"assistant","content":content,TRUNCATED:true})
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| "unsupported or malformed protocol text".into())
}
fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    v.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| "malformed protocol array".into())
}
fn translate_tools<'a>(
    tools: &'a [Value],
    protocol: Protocol,
) -> Result<PreparedTools<'a>, String> {
    if protocol == Protocol::ChatCompletions {
        return Ok(PreparedTools(PreparedToolsKind::ChatCompletions(tools)));
    }
    if protocol == Protocol::Responses {
        let mut translated = Vec::with_capacity(tools.len());
        for tool in tools {
            if tool["type"] != "function" {
                return Err("only function tools are supported".into());
            }
            let function = &tool["function"];
            let name = text(function, "name")?;
            let parameters = function
                .get("parameters")
                .filter(|v| v.is_object())
                .ok_or("function parameters must be an object")?;
            // Preserve the host's non-strict schemas instead of letting a provider
            // normalize optional arguments into required properties.
            translated.push(ResponsesTool {
                r#type: "function",
                name,
                parameters,
                description: function.get("description"),
                strict: function.get("strict").unwrap_or(&FALSE_VALUE),
            });
        }
        return Ok(PreparedTools(PreparedToolsKind::Responses(translated)));
    }
    let mut translated = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool["type"] != "function" {
            return Err("only function tools are supported".into());
        }
        let function = &tool["function"];
        let name = text(function, "name")?;
        let input_schema = function
            .get("parameters")
            .filter(|v| v.is_object())
            .ok_or("function parameters must be an object")?;
        translated.push(AnthropicTool {
            name,
            input_schema,
            description: function.get("description"),
            strict: function.get("strict"),
        });
    }
    Ok(PreparedTools(PreparedToolsKind::Anthropic(translated)))
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesMessagePart<'a> {
    OutputText { text: &'a str, annotations: [(); 0] },
    Refusal { refusal: &'a str },
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ResponsesInputItem<'a> {
    RoleMessage {
        role: &'a str,
        content: &'a str,
    },
    FunctionCallOutput {
        r#type: &'static str,
        call_id: &'a str,
        output: &'a str,
    },
    FunctionCall {
        r#type: &'static str,
        call_id: &'a str,
        name: &'a str,
        arguments: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'static str>,
    },
    AssistantMessage {
        r#type: &'static str,
        role: &'static str,
        content: Vec<ResponsesMessagePart<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'static str>,
    },
    Reasoning {
        r#type: &'static str,
        summary: &'a [Value],
        #[serde(skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<&'a [Value]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'static str>,
    },
}

fn responses_replay_items<'a>(
    message: &'a Value,
    output: &'a Value,
    validated: bool,
    input: &mut Vec<ResponsesInputItem<'a>>,
) -> Result<(), String> {
    let items = output.as_array().ok_or("missing Responses output")?;
    let expected_content = (!validated)
        .then(|| message.get("content").and_then(Value::as_str))
        .flatten();
    let expected_calls = (!validated)
        .then(|| message.get("tool_calls").and_then(Value::as_array))
        .flatten();
    let mut content_pos = 0usize;
    let mut content_matches = expected_content.is_some();
    let mut has_non_whitespace = false;
    let mut call_index = 0usize;
    let mut calls_match = expected_calls.is_some();

    for item in items {
        if !validated && item.get("status").is_some_and(|v| v != "completed") {
            return Err("incomplete Responses output item".into());
        }
        let status = item.get("status").map(|_| "completed");
        let parsed = match text(item, "type")? {
            "function_call" => {
                let call_id = text(item, "call_id")?;
                let name = text(item, "name")?;
                let arguments = text(item, "arguments")?;
                if !validated {
                    if calls_match {
                        calls_match = expected_calls
                            .and_then(|calls| calls.get(call_index))
                            .is_some_and(|call| {
                                tool_call_matches(call, call_id, name, |args| args == arguments)
                            });
                    }
                    call_index += 1;
                }
                let id = match item.get("id") {
                    Some(v) => Some(v.as_str().ok_or("invalid Responses item ID")?),
                    None => None,
                };
                ResponsesInputItem::FunctionCall {
                    r#type: "function_call",
                    call_id,
                    name,
                    arguments,
                    id,
                    status,
                }
            }
            "message" => {
                if !validated && item["role"] != "assistant" {
                    return Err("expected assistant role".into());
                }
                let raw_parts = array(item, "content")?;
                let mut parts = Vec::with_capacity(raw_parts.len());
                for part in raw_parts {
                    match text(part, "type")? {
                        "output_text" => {
                            let value = text(part, "text")?;
                            if !validated {
                                has_non_whitespace |= !value.trim().is_empty();
                                if let Some(expected) = expected_content {
                                    if content_matches && expected[content_pos..].starts_with(value)
                                    {
                                        content_pos += value.len();
                                    } else {
                                        content_matches = false;
                                    }
                                }
                            }
                            parts.push(ResponsesMessagePart::OutputText {
                                text: value,
                                annotations: [],
                            });
                        }
                        "refusal" => {
                            let value = text(part, "refusal")?;
                            if !validated {
                                has_non_whitespace |= !value.trim().is_empty();
                                if let Some(expected) = expected_content {
                                    if content_matches && expected[content_pos..].starts_with(value)
                                    {
                                        content_pos += value.len();
                                    } else {
                                        content_matches = false;
                                    }
                                }
                            }
                            parts.push(ResponsesMessagePart::Refusal { refusal: value });
                        }
                        _ => return Err("unsupported Responses content capability".into()),
                    }
                }
                let phase = match item.get("phase") {
                    Some(phase) => {
                        if !validated
                            && !phase.is_null()
                            && !matches!(phase.as_str(), Some("commentary" | "final_answer"))
                        {
                            return Err("invalid Responses message phase".into());
                        }
                        Some(phase)
                    }
                    None => None,
                };
                let id = match item.get("id") {
                    Some(v) => Some(v.as_str().ok_or("invalid Responses item ID")?),
                    None => None,
                };
                ResponsesInputItem::AssistantMessage {
                    r#type: "message",
                    role: "assistant",
                    content: parts,
                    phase,
                    id,
                    status,
                }
            }
            "reasoning" => {
                let summary = array(item, "summary")?;
                if !validated {
                    for part in summary {
                        if part["type"] != "summary_text" {
                            return Err("unsupported reasoning summary".into());
                        }
                        text(part, "text")?;
                    }
                }
                let encrypted_content = match item.get("encrypted_content") {
                    Some(encrypted) => {
                        if !validated && !encrypted.is_null() && !encrypted.is_string() {
                            return Err("invalid encrypted reasoning".into());
                        }
                        Some(encrypted)
                    }
                    None => None,
                };
                let content = match item.get("content") {
                    Some(parts) => {
                        let arr = parts.as_array().ok_or("invalid reasoning content")?;
                        if !validated {
                            for part in arr {
                                if part["type"] != "reasoning_text" {
                                    return Err("unsupported reasoning content".into());
                                }
                                text(part, "text")?;
                            }
                        }
                        Some(arr.as_slice())
                    }
                    None => None,
                };
                let id = match item.get("id") {
                    Some(v) => Some(v.as_str().ok_or("invalid Responses item ID")?),
                    None => None,
                };
                ResponsesInputItem::Reasoning {
                    r#type: "reasoning",
                    summary: summary.as_slice(),
                    encrypted_content,
                    content,
                    id,
                    status,
                }
            }
            _ => return Err("unsupported Responses output capability".into()),
        };
        input.push(parsed);
    }

    if !validated {
        if call_index == 0 && !has_non_whitespace {
            return Err("assistant response has neither tools nor nonempty text".into());
        }
        let content_ok = content_matches
            && expected_content.is_some_and(|expected| content_pos == expected.len());
        let calls_ok = calls_match && expected_calls.is_some_and(|calls| calls.len() == call_index);
        if !content_ok || !calls_ok {
            return Err("Responses replay does not match assistant message".into());
        }
    }
    Ok(())
}

fn responses_input<'a>(
    messages: &'a [Value],
    session: Option<&RequestSession>,
) -> Result<Vec<ResponsesInputItem<'a>>, String> {
    let mut input = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        match text(message, "role")? {
            role @ ("system" | "developer" | "user") => {
                input.push(ResponsesInputItem::RoleMessage {
                    role,
                    content: text(message, "content")?,
                });
            }
            "tool" => {
                input.push(ResponsesInputItem::FunctionCallOutput {
                    r#type: "function_call_output",
                    call_id: text(message, "tool_call_id")?,
                    output: text(message, "content")?,
                });
            }
            "assistant" => {
                if let Some(output) = message.get("_responses_output") {
                    // Metadata is only replayable if it describes exactly the exposed
                    // canonical message. Never hide tool calls from agent validation.
                    let validated = session.is_some_and(|s| s.is_validated(index));
                    responses_replay_items(message, output, validated, &mut input)?;
                } else {
                    if let Some(content) = message.get("content").filter(|v| !v.is_null()) {
                        let content = content.as_str().ok_or("unsupported assistant content")?;
                        input.push(ResponsesInputItem::RoleMessage {
                            role: "assistant",
                            content,
                        });
                    }
                    if let Some(calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
                        for call in calls.as_array().ok_or("invalid tool calls")? {
                            if call["type"] != "function" {
                                return Err("unsupported tool call type".into());
                            }
                            input.push(ResponsesInputItem::FunctionCall {
                                r#type: "function_call",
                                call_id: text(call, "id")?,
                                name: text(&call["function"], "name")?,
                                arguments: text(&call["function"], "arguments")?,
                                id: None,
                                status: None,
                            });
                        }
                    }
                }
            }
            _ => return Err("unsupported message role".into()),
        }
    }
    Ok(input)
}

fn responses_output(output: &Value) -> Result<Value, String> {
    let items = output.as_array().ok_or("missing Responses output")?;
    let mut content = String::new();
    let mut calls = Vec::new();
    let mut replay = Vec::new();
    for item in items {
        if item.get("status").is_some_and(|v| v != "completed") {
            return Err("incomplete Responses output item".into());
        }
        let mut clean = match text(item, "type")? {
            "function_call" => {
                let id = text(item, "call_id")?;
                let name = text(item, "name")?;
                let arguments = text(item, "arguments")?;
                calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}}));
                json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments})
            }
            "message" => {
                if item["role"] != "assistant" {
                    return Err("expected assistant role".into());
                }
                let mut parts = Vec::new();
                for part in array(item, "content")? {
                    match text(part, "type")? {
                        "output_text" => {
                            let value = text(part, "text")?;
                            content.push_str(value);
                            parts.push(json!({"type":"output_text","text":value,"annotations":[]}));
                        }
                        "refusal" => {
                            let value = text(part, "refusal")?;
                            content.push_str(value);
                            parts.push(json!({"type":"refusal","refusal":value}));
                        }
                        _ => return Err("unsupported Responses content capability".into()),
                    }
                }
                let mut message = json!({"type":"message","role":"assistant","content":parts});
                if let Some(phase) = item.get("phase") {
                    if !phase.is_null()
                        && !matches!(phase.as_str(), Some("commentary" | "final_answer"))
                    {
                        return Err("invalid Responses message phase".into());
                    }
                    message["phase"] = phase.clone();
                }
                message
            }
            "reasoning" => {
                let mut reasoning = json!({"type":"reasoning","summary":array(item,"summary")?});
                for part in array(item, "summary")? {
                    if part["type"] != "summary_text" {
                        return Err("unsupported reasoning summary".into());
                    }
                    text(part, "text")?;
                }
                if let Some(encrypted) = item.get("encrypted_content") {
                    if !encrypted.is_null() && !encrypted.is_string() {
                        return Err("invalid encrypted reasoning".into());
                    }
                    reasoning["encrypted_content"] = encrypted.clone();
                }
                if let Some(parts) = item.get("content") {
                    for part in parts.as_array().ok_or("invalid reasoning content")? {
                        if part["type"] != "reasoning_text" {
                            return Err("unsupported reasoning content".into());
                        }
                        text(part, "text")?;
                    }
                    reasoning["content"] = parts.clone();
                }
                reasoning
            }
            _ => return Err("unsupported Responses output capability".into()),
        };
        if let Some(id) = item.get("id") {
            if !id.is_string() {
                return Err("invalid Responses item ID".into());
            }
            clean["id"] = id.clone();
        }
        if item.get("status").is_some() {
            clean["status"] = json!("completed");
        }
        replay.push(clean);
    }
    let message =
        json!({"role":"assistant","content":content,"tool_calls":calls,"_responses_output":replay});
    chat_message(json!({"choices":[{"message":message}]}))
}

// Incrementally frame SSE, but expose no text or tools until a completed response.
// The take limit bounds even a malicious unterminated line; ureq bounds wall time.
fn responses_stream(reader: impl std::io::Read) -> Result<Value, String> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(reader.take((RESPONSE_LIMIT + 1) as u64));
    let mut total = 0;
    let mut data = String::new();
    let mut event = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let count = reader
            .read_line(&mut line)
            .map_err(|_| "failed to read Responses stream")?;
        total += count;
        if total > RESPONSE_LIMIT {
            return Err("model response exceeds 2 MiB limit".into());
        }
        if count == 0 {
            return Err("Responses stream ended without response.completed".into());
        }
        let trimmed = line.strip_suffix('\n').unwrap_or(&line);
        let line = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        if line.is_empty() {
            if data.is_empty() {
                event.clear();
                continue;
            }
            let value: Value =
                serde_json::from_str(&data).map_err(|_| "invalid Responses event JSON")?;
            let kind = text(&value, "type")?;
            if !event.is_empty() && event != kind {
                return Err("inconsistent Responses event type".into());
            }
            match kind {
                "response.completed" => {
                    let response = &value["response"];
                    if response["status"] != "completed"
                        || response.get("error").is_some_and(|e| !e.is_null())
                    {
                        return Err("Responses completion is not successful".into());
                    }
                    let message = responses_output(&response["output"])?;
                    return Ok(attach_usage(
                        message,
                        response.get("usage"),
                        "input_tokens",
                        "output_tokens",
                    ));
                }
                "response.incomplete"
                    if value["response"]["incomplete_details"]["reason"] == "max_output_tokens" =>
                {
                    let mut partial = String::new();
                    for item in array(&value["response"], "output")? {
                        if item["type"] == "message" {
                            for part in item["content"].as_array().into_iter().flatten() {
                                if let Some(t) = part["text"].as_str() {
                                    partial.push_str(t);
                                }
                            }
                        }
                    }
                    return Ok(truncated(&partial));
                }
                "response.failed" | "response.incomplete" | "error" => {
                    return Err("Responses inference failed or incomplete".into())
                }
                kind if kind.starts_with("response.") => {}
                _ => return Err("unsupported Responses event".into()),
            }
            data.clear();
            event.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            data.push('\n');
        } else if let Some(value) = line.strip_prefix("event:") {
            if !event.is_empty() {
                return Err("duplicate Responses event type".into());
            }
            event = value.strip_prefix(' ').unwrap_or(value).into();
        } else if !line.starts_with(':') && !line.starts_with("id:") && !line.starts_with("retry:")
        {
            return Err("invalid Responses stream framing".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn prepared_session_matches_unprepared_serialization_over_64_turns() {
        let tools: Vec<Value> = (0..20)
            .map(|i| {
                json!({
                    "type": "function",
                    "function": {
                        "name": format!("tool_{i}"),
                        "description": format!("Tool {i} description"),
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "step": {"type": "integer"}
                            },
                            "required": ["path"]
                        }
                    }
                })
            })
            .collect();

        for protocol in [
            Protocol::Responses,
            Protocol::Anthropic,
            Protocol::ChatCompletions,
        ] {
            let client =
                ChatClient::with_protocol("http://127.0.0.1:9/v1", "test-model", None, protocol)
                    .unwrap();
            let prepared = client.prepare_tools(&tools).unwrap();
            let mut session = RequestSession::new();
            let mut messages = vec![
                json!({"role": "system", "content": "system"}),
                json!({"role": "user", "content": "task"}),
            ];

            let started = Instant::now();
            let mut total_bytes = 0usize;
            for turn in 1..=64 {
                let body = client
                    .serialize_request(&messages, &prepared, Some(&mut session))
                    .unwrap();
                total_bytes += body.len();
                if turn == 64 {
                    let uncached = client
                        .serialize_request(&messages, &prepared, None)
                        .unwrap();
                    assert_eq!(body, uncached);
                }
                let call_id = format!("c{turn}");
                let args = json!({"path": format!("file_{turn}.rs"), "step": turn});
                let assistant = match protocol {
                    Protocol::Responses => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }],
                        "_responses_output": [
                            {"type": "reasoning", "id": format!("r{turn}"), "summary": [{"type": "summary_text", "text": "thinking"}], "encrypted_content": "opaque"},
                            {"type": "message", "id": format!("m{turn}"), "status": "completed", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": format!("step {turn}"), "annotations": []}]},
                            {"type": "function_call", "id": format!("f{turn}"), "status": "completed", "call_id": call_id, "name": "tool_0", "arguments": args.to_string()}
                        ]
                    }),
                    Protocol::Anthropic => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }],
                        "_anthropic_content": [
                            {"type": "text", "text": format!("step {turn}")},
                            {"type": "tool_use", "id": call_id, "name": "tool_0", "input": args}
                        ]
                    }),
                    Protocol::ChatCompletions => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }]
                    }),
                };
                messages.push(assistant);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": "x".repeat(4096)
                }));
            }
            let elapsed = started.elapsed();
            assert!(total_bytes > 0);
            eprintln!(
                "pure 64-turn serialize_request {protocol:?}: {elapsed:?} ({total_bytes} total wire bytes)"
            );
        }
    }

    #[test]
    fn session_invalidation_after_compaction_matches_unprepared_serialization() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "tool_0",
                "description": "Inspect a file",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }
        })];

        for protocol in [
            Protocol::Responses,
            Protocol::Anthropic,
            Protocol::ChatCompletions,
        ] {
            let client =
                ChatClient::with_protocol("http://127.0.0.1:9/v1", "test-model", None, protocol)
                    .unwrap();
            let prepared = client.prepare_tools(&tools).unwrap();
            let mut session = RequestSession::new();
            let mut messages = vec![
                json!({"role": "system", "content": "system"}),
                json!({"role": "user", "content": "task"}),
            ];

            let sentinels = [
                "ELIDED_SENTINEL_TURN_1",
                "ELIDED_SENTINEL_TURN_2",
                "PROTECTED_SENTINEL_TURN_3",
            ];
            for (idx, sentinel) in sentinels.iter().enumerate() {
                let turn = idx + 1;
                let call_id = format!("c{turn}");
                let args = json!({"path": format!("file_{turn}.rs")});
                let assistant = match protocol {
                    Protocol::Responses => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }],
                        "_responses_output": [
                            {"type": "message", "id": format!("m{turn}"), "status": "completed", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": format!("step {turn}"), "annotations": []}]},
                            {"type": "function_call", "id": format!("f{turn}"), "status": "completed", "call_id": call_id, "name": "tool_0", "arguments": args.to_string()}
                        ]
                    }),
                    Protocol::Anthropic => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }],
                        "_anthropic_content": [
                            {"type": "text", "text": format!("step {turn}")},
                            {"type": "tool_use", "id": call_id, "name": "tool_0", "input": args}
                        ]
                    }),
                    Protocol::ChatCompletions => json!({
                        "role": "assistant",
                        "content": format!("step {turn}"),
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": "tool_0", "arguments": args.to_string()}
                        }]
                    }),
                };
                messages.push(assistant);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": json!({"data": sentinel}).to_string()
                }));
            }

            let before = client
                .serialize_request(&messages, &prepared, Some(&mut session))
                .unwrap();
            let before_str = String::from_utf8(before).unwrap();
            for sentinel in sentinels {
                assert!(before_str.contains(sentinel));
            }
            for index in 0..messages.len() {
                assert!(session.is_validated(index));
            }

            // Simulate in-place compaction of the first two tool results (indices 3 and 5).
            for index in [3usize, 5usize] {
                let omitted = messages[index]["content"].as_str().unwrap().len();
                let placeholder = json!({
                    "elided": true,
                    "omitted_bytes": omitted,
                    "note": "earlier tool result removed to fit the context window; call the tool again if its content is needed"
                });
                messages[index] = json!({
                    "role": "tool",
                    "tool_call_id": messages[index]["tool_call_id"],
                    "content": placeholder.to_string()
                });
            }
            session.invalidate_tool_results();

            // Non-tool entries stay validated; tool entries are invalidated.
            for index in [0usize, 1, 2, 4, 6] {
                assert!(
                    session.is_validated(index),
                    "non-tool index {index} should remain validated for {protocol:?}"
                );
            }
            for index in [3usize, 5, 7] {
                assert!(
                    !session.is_validated(index),
                    "tool index {index} should be invalidated for {protocol:?}"
                );
            }

            let after = client
                .serialize_request(&messages, &prepared, Some(&mut session))
                .unwrap();
            let uncached = client
                .serialize_request(&messages, &prepared, None)
                .unwrap();
            assert_eq!(after, uncached);

            let after_str = String::from_utf8(after).unwrap();
            assert!(
                !after_str.contains("ELIDED_SENTINEL_TURN_1"),
                "elided turn 1 content leaked in {protocol:?}"
            );
            assert!(
                !after_str.contains("ELIDED_SENTINEL_TURN_2"),
                "elided turn 2 content leaked in {protocol:?}"
            );
            assert!(after_str.contains("PROTECTED_SENTINEL_TURN_3"));
            assert!(after_str.contains("elided"));
            for index in [3usize, 5, 7] {
                assert!(session.is_validated(index));
            }
        }
    }

    #[test]
    fn scrub_redacts_quoted_prefixed_jwt_and_base64_credentials() {
        let input = "Invalid API key 'sk-marker-0123456789abcdef0123456789' token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.sig1234567890, (AbCdEfGhIjKlMnOpQrSt+UvWx/Yz0123=)";
        let scrubbed = scrub(input, None);
        assert_eq!(
            scrubbed,
            "Invalid API key '[redacted]' token=[redacted], ([redacted])"
        );
    }

    #[test]
    fn scrub_redacts_known_prefixes_and_bearer_tokens() {
        let input = concat!(
            "keys: \"pk-live123456\", ghp_abcdefghijklmnop1234, ",
            "AIzaSyD1234567890abcdef, Authorization: Bearer my-secret-token-99"
        );
        let scrubbed = scrub(input, None);
        assert_eq!(
            scrubbed,
            "keys: \"[redacted]\", [redacted], [redacted], Authorization: Bearer [redacted]"
        );
        assert_eq!(scrub("Missing Bearer token", None), "Missing Bearer token");
        assert_eq!(
            scrub("Bearer authentication required", None),
            "Bearer authentication required"
        );
    }

    #[test]
    fn scrub_redacts_all_alphabetic_and_base64_without_digits() {
        let alpha_lower = "abcdefghijklmnopqrstuvwxyz";
        let alpha_mixed = "AbCdEfGhIjKlMnOpQrStUvWx";
        let b64_no_digits = "AbCdEfGhIjKlMnOpQrSt+UvWx/YzAbCd=";
        let input = format!("bad '{alpha_lower}' ({alpha_mixed}) [{b64_no_digits}]");
        let scrubbed = scrub(&input, None);
        assert_eq!(scrubbed, "bad '[redacted]' ([redacted]) [[redacted]]");
    }

    #[test]
    fn scrub_strips_exact_and_trimmed_api_key() {
        let key = "my-local-dev-key";
        let input = format!("Rejected credential '{key}' in header");
        let scrubbed = scrub(&input, Some(key));
        assert_eq!(scrubbed, "Rejected credential '[redacted]' in header");

        let padded = "  shortkey  ";
        let scrubbed_padded = scrub("echo shortkey here", Some(padded));
        assert_eq!(scrubbed_padded, "echo [redacted] here");
    }

    #[test]
    fn scrub_redacts_wrapped_urls() {
        let input = concat!(
            "See 'https://api.example.com/v1?key=secret' ",
            "<https://foo.bar/a> (http://127.0.0.1:8080/x) ",
            "url=https://example.org/path."
        );
        let scrubbed = scrub(input, None);
        assert_eq!(scrubbed, "See '[url]' <[url]> ([url]) url=[url].");
    }

    #[test]
    fn scrub_preserves_error_codes_context_overflow_and_utf8() {
        let overflow = "code=context_length_exceeded type=invalid_request_error message=This model's maximum context length is 8192 tokens";
        assert_eq!(scrub(overflow, None), overflow);
        assert_eq!(scrub("authentication_error", None), "authentication_error");
        assert_eq!(
            scrub("model_context_window_exceeded", None),
            "model_context_window_exceeded"
        );
        assert_eq!(
            scrub("POST /v1/chat/completions", None),
            "POST /v1/chat/completions"
        );

        let utf8 = "Erreur ‘sk-marker-0123456789abcdef0123456789’ — résumé 日本語";
        assert_eq!(scrub(utf8, None), "Erreur ‘[redacted]’ — résumé 日本語");
    }
}

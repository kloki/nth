//! What every protocol's requests share: the one HTTP client, the headers
//! and deadlines they agree on, and the facts about an HTTP failure that
//! decide a retry and tell a refusal as too long, or as one no wait fixes,
//! from the rest. Nothing here knows any one protocol's shapes: error codes
//! are read wherever the common error bodies put them.

use std::time::Duration;

use nth_protocol::Request;

const USER_AGENT: &str = concat!("nth/", env!("CARGO_PKG_VERSION"));
/// A server that does not answer the handshake this fast is down or
/// unreachable; waiting longer only delays the retry.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest silence tolerated between two chunks of a reply. A whole
/// reply may take minutes, so there is no overall deadline, but a dead
/// connection would otherwise hang the turn forever. Long, since a
/// reasoning model may stream nothing for minutes while it thinks, and
/// DeepSeek asks clients to wait at least 15; a live stream that sends
/// keep-alive comments resets it with each. opencode waits as long.
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The longest wait from sending a request to its response's headers. A
/// server that accepted the connection but never answers, or a proxy that
/// holds the reply back, would otherwise hang the turn before the idle
/// deadline above starts. Generous, since the wait includes uploading the
/// request (up to 25 MiB of images on a slow uplink) and some local servers
/// send no headers until they have processed the whole prompt; opencode
/// waits as long. Not the client's own timeout, which would also cut a long
/// reply's body.
pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);
/// [`RESPONSE_TIMEOUT`] for the model families that may send no headers
/// for minutes: Gemini while it thinks before a large tool call, DeepSeek
/// while a request waits in its queue. opencode waits as long.
const LONG_RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);
/// The catalogue `family` prefixes that get [`LONG_RESPONSE_TIMEOUT`]
/// (`gemini-pro`, `deepseek-flash` and the like).
const SLOW_STARTING_FAMILIES: &[&str] = &["gemini", "deepseek"];
/// The longest wait for a refusal's body; its status alone still says
/// whether to retry, so a body that never ends is read as empty.
pub(crate) const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// How every endpoint is reached; `Providers` shares one between them, and
/// every request nth makes goes through it, so it names nth once here.
pub(crate) fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
}

/// How long to wait for the headers of a request to a model of `family`,
/// as the catalogue names it; a model it does not know waits as long as
/// most.
pub(crate) fn response_timeout(family: Option<&str>) -> Duration {
    let slow = family.is_some_and(|family| {
        SLOW_STARTING_FAMILIES
            .iter()
            .any(|prefix| family.starts_with(prefix))
    });
    if slow {
        LONG_RESPONSE_TIMEOUT
    } else {
        RESPONSE_TIMEOUT
    }
}

/// Which session `request` is for, as opencode names it: Go routes and
/// caches on `x-opencode-session`, and the parent ties a subagent's
/// requests to the session that started it.
pub(crate) fn session(
    builder: reqwest::RequestBuilder,
    request: &Request<'_>,
) -> reqwest::RequestBuilder {
    let builder = builder
        .header("x-opencode-session", request.session_id)
        .header("x-opencode-session-id", request.session_id);
    match request.parent_session_id {
        Some(parent) => builder.header("x-opencode-parent-session-id", parent),
        None => builder,
    }
}

/// How long the server asked to wait, from `Retry-After-Ms` or the usual
/// `Retry-After` in seconds; the HTTP-date form is not supported, and a
/// value no `Duration` holds (negative, `inf`, huge) counts as absent.
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<f64>().ok())
    };
    if let Some(ms) = number("retry-after-ms") {
        return Duration::try_from_secs_f64(ms / 1000.0).ok();
    }
    number("retry-after").and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
}

/// A rate limit or a transient server failure, worth trying again.
pub(crate) fn transient(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Whether the request itself may be retried: the connection failed or
/// timed out, possibly part-way through the stream. Other errors (a bad
/// URL, an undecodable body) fail the same way every time.
pub(crate) fn retryable(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

/// The host `error` says this machine has no network path to: its name
/// did not resolve, or the system has no route or interface to it. A
/// refused connection is not one: something answered, so it is the
/// server's state, retried on the general budget.
pub(crate) fn unreachable(error: &reqwest::Error) -> Option<String> {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    let found = std::iter::from_fn(|| {
        let current = cause?;
        cause = current.source();
        Some(current)
    })
    .any(no_path);
    found.then(|| {
        error
            .url()
            .and_then(|url| url.host_str())
            .unwrap_or("the provider")
            .to_string()
    })
}

/// Whether one link of an error's chain says there is no network path:
/// hyper's connector names every resolver failure `dns error` (the system
/// resolver's or reqwest's own), and the system reports a missing route or
/// interface as these kinds. hyper-util exposes no type for the former, so
/// it is matched on its `Display` text, which
/// `a_name_that_does_not_resolve_is_unreachable` guards against a release
/// that rewords it.
fn no_path(error: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind;
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return matches!(
            io.kind(),
            ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable | ErrorKind::NetworkDown
        );
    }
    error.to_string() == "dns error"
}

/// How providers phrase a refusal as the input being too long, lowercased:
/// OpenAI's `context_length_exceeded`, Anthropic's `prompt is too long`,
/// Gemini's `exceeds the maximum`, and the rest of the family. Every phrase
/// is about the request itself; a bare `token limit` is not, since an
/// account's billing refusal says it too.
const TOO_LONG: &[&str] = &[
    "context length",
    "context_length_exceeded",
    // Anthropic's usual wording: the input plus the requested `max_tokens`
    // exceed the window.
    "context limit",
    "maximum context",
    "prompt is too long",
    "input is too long",
    "exceeds the maximum",
    "exceeds the token limit",
    "too many tokens",
    // LiteLLM's `ContextWindowExceededError`.
    "context window exceeded",
    // Z.ai's code 1261, in its three wordings.
    "prompt too long",
    "prompt exceeds max length",
    "prompt 超长",
    // OpenCode Go: "too large for the model's configured input limit".
    "configured input limit",
];

/// Whether `text`, an error body or message, says the input is too long.
/// A substring match, case-insensitively: providers wrap the phrase in
/// JSON, punctuation and words of their own, and on a 400, 413 or 422 a
/// body that says this is a context overflow far more often than not.
pub(crate) fn too_long(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    TOO_LONG.iter().any(|pattern| lower.contains(pattern))
}

/// Whether a non-2xx response refused the request as the conversation no
/// longer fitting the model's context window. Best-effort and
/// conservative: only the statuses providers use for it, and only when the
/// body says the input is too long, so an ordinary failure stays the
/// status error it was.
pub(crate) fn context_overflow(status: reqwest::StatusCode, body: &str) -> bool {
    matches!(status.as_u16(), 400 | 413 | 422) && too_long(body)
}

/// A refusal no wait and no compaction fixes, which you must act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Denial {
    /// The provider's content policy blocked the request or its reply,
    /// with the code that says so: the one thing a NewAPI proxy's word
    /// filter, worded as a server error, says about it.
    ContentPolicy { code: String },
    /// The account is out of credit, or over its plan's limit.
    Quota,
}

impl Denial {
    /// The error that carries it, with what the refusal said, if anything
    /// worth showing.
    pub(crate) fn describe(&self, message: Option<&str>) -> String {
        let lead = match self {
            Denial::ContentPolicy { code } => {
                format!("refused by the provider's content policy ({code})")
            }
            Denial::Quota => "the account is out of credit or over its plan's limit".into(),
        };
        match message {
            Some(message) => format!("{lead}: {message}"),
            None => lead,
        }
    }

    /// What a refusal's error `codes` (lowercased), its `status` and its
    /// `text` say, as opencode reads them; `status` is `None` for an error
    /// reported inside a stream without one. A content policy is known by
    /// its code alone, whatever the status: NewAPI proxies send their word
    /// filter as a 500. An account out of credit is a 402, a code that says
    /// so, or a 429 worded as a spent quota rather than a throttle.
    pub(crate) fn of(
        codes: &[String],
        status: Option<reqwest::StatusCode>,
        text: &str,
    ) -> Option<Denial> {
        let coded = |known: &[&str]| codes.iter().find(|code| known.contains(&code.as_str()));
        if let Some(code) = coded(CONTENT_POLICY_CODES) {
            return Some(Denial::ContentPolicy { code: code.clone() });
        }
        let status = status.map(|status| status.as_u16());
        let quota = status == Some(402)
            || coded(QUOTA_CODES).is_some()
            || (status == Some(429) && spent_quota(text));
        quota.then_some(Denial::Quota)
    }

    /// As [`Denial::of`], for a refused request's whole `body`.
    pub(crate) fn of_body(status: reqwest::StatusCode, body: &str) -> Option<Denial> {
        let codes = serde_json::from_str::<serde_json::Value>(body)
            .map(|value| error_codes(&value))
            .unwrap_or_default();
        Denial::of(&codes, Some(status), body)
    }
}

/// The codes providers and gateways mark a content-policy refusal with,
/// lowercased, as opencode lists them: Azure's, OpenRouter's, Alibaba's,
/// Gemini's and OpenAI's (`cyber_policy` its cybersecurity safeguard), and
/// NewAPI proxies' word filter.
const CONTENT_POLICY_CODES: &[&str] = &[
    "content_filter",
    "content_moderation",
    "responsibleaipolicyviolation",
    "content_policy_violation",
    "image_content_policy_violation",
    "cyber_policy",
    "refusal",
    "datainspectionfailed",
    "moderation_blocked",
    "safety",
    "prohibited_content",
    "blocklist",
    "image_safety",
    "content_blocked",
    "sensitive_words_detected",
];

/// The codes for an account out of credit or over its plan, lowercased:
/// OpenAI's `insufficient_quota`, Anthropic's `billing_error`, and OpenCode
/// Zen's and Go's typed caps.
const QUOTA_CODES: &[&str] = &[
    "insufficient_quota",
    "usage_not_included",
    "billing_error",
    "gousagelimiterror",
    "budgetlimiterror",
    "freeusagelimiterror",
    "creditlimitexceeded",
];

/// How a 429 says the account's quota is spent, lowercased with `-` and
/// `_` read as spaces, each with the word before it, with or without a
/// separator, that makes it a throttle instead: Cerebras's per-minute
/// `token_quota_exceeded` and a "request rate limit exhausted" (or
/// "ratelimit exhausted") pass once a wait does.
const SPENT_QUOTA: &[(&str, Option<&str>)] = &[
    ("insufficient quota", None),
    ("insufficient balance", None),
    ("quota exceeded", Some("token")),
    ("quotaexceeded", Some("token")),
    ("budget exceeded", None),
    ("usage limit", None),
    ("limit exhausted", Some("rate")),
    ("package has expired", None),
    ("plan does not yet include", None),
];

/// Whether a 429's `text` says the account's quota is spent, not that it
/// asked too fast.
fn spent_quota(text: &str) -> bool {
    let text = text.to_ascii_lowercase().replace(['-', '_'], " ");
    SPENT_QUOTA.iter().any(|(phrase, throttle)| {
        text.match_indices(phrase).any(|(at, _)| {
            throttle.is_none_or(|throttle| !text[..at].trim_end().ends_with(throttle))
        })
    })
}

/// The error codes a provider's error, as JSON, carries, lowercased:
/// `code`, `type` and `error_type` at its top, in its `error` and in a
/// failed response's `error`, and the codes nested in an error's
/// `innererror` (Azure) and `metadata` (OpenRouter). Numbers are left
/// out: they are statuses, not codes.
pub(crate) fn error_codes(value: &serde_json::Value) -> Vec<String> {
    let errors = [
        Some(value),
        value.get("error"),
        value
            .get("response")
            .and_then(|response| response.get("error")),
    ];
    let mut codes = Vec::new();
    for error in errors.into_iter().flatten() {
        let fields = [
            error.get("code"),
            error.get("type"),
            error.get("error_type"),
            error.get("innererror").and_then(|inner| inner.get("code")),
            error
                .get("metadata")
                .and_then(|metadata| metadata.get("error_type")),
        ];
        codes.extend(
            fields
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_ascii_lowercase),
        );
    }
    codes
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A resolver that never finds a host, as when the network is gone.
    struct NoDns;

    impl reqwest::dns::Resolve for NoDns {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async { Err("failed to lookup address information".into()) })
        }
    }

    /// What a request to `api.example.com` fails with when no name
    /// resolves, without asking the real resolver.
    pub(crate) async fn unresolved() -> reqwest::Error {
        reqwest::Client::builder()
            .dns_resolver(std::sync::Arc::new(NoDns))
            .build()
            .expect("client")
            .get("https://api.example.com/v1/chat")
            .send()
            .await
            .expect_err("nothing resolves")
    }

    #[tokio::test]
    async fn a_name_that_does_not_resolve_is_unreachable() {
        assert_eq!(
            unreachable(&unresolved().await).as_deref(),
            Some("api.example.com")
        );
    }

    #[tokio::test]
    async fn a_refused_connection_is_not_unreachable() {
        // A port nothing listens on any more: the host answers, with a refusal.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let error = reqwest::Client::new()
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect_err("refused");
        assert!(error.is_connect(), "{error:?}");
        assert_eq!(unreachable(&error), None);
    }

    #[test]
    fn no_route_or_interface_is_no_path() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::NetworkUnreachable,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkDown,
        ] {
            assert!(no_path(&Error::from(kind)), "{kind:?}");
        }
        assert!(!no_path(&Error::from(ErrorKind::ConnectionRefused)));
        assert!(!no_path(&Error::from(ErrorKind::TimedOut)));
    }

    #[test]
    fn retry_after_reads_seconds_or_milliseconds() {
        let header = |name: &'static str, value: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(name, value.parse().expect("header"));
            headers
        };

        assert_eq!(
            retry_after(&header("retry-after", "3")),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_after(&header("retry-after-ms", "1500")),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_after(&header("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT")),
            None,
            "the HTTP-date form is not parsed"
        );
        for unholdable in ["inf", "1e30", "-1", "NaN"] {
            assert_eq!(
                retry_after(&header("retry-after", unholdable)),
                None,
                "{unholdable} is not a wait"
            );
        }
        assert_eq!(retry_after(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn only_connection_failures_are_retryable() {
        let bad_url = reqwest::Client::new()
            .get("not a url")
            .build()
            .expect_err("not a url");
        assert!(!retryable(&bad_url));
        assert!(transient(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(transient(reqwest::StatusCode::BAD_GATEWAY));
        assert!(!transient(reqwest::StatusCode::BAD_REQUEST));
    }

    #[test]
    fn the_bodies_providers_send_for_a_too_long_request_are_recognised() {
        let bad_request = reqwest::StatusCode::BAD_REQUEST;
        // OpenAI chat completions and its responses API.
        assert!(context_overflow(
            bad_request,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 8896 tokens (8896 in the messages, 0 in the completion). Please reduce the length of the messages.","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}"#
        ));
        assert!(context_overflow(
            bad_request,
            r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}"#
        ));
        // Anthropic.
        assert!(context_overflow(
            bad_request,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213866 tokens > 200000 maximum"}}"#
        ));
        // Its usual wording when the input plus the requested `max_tokens`
        // exceed the window: what nth hits when it asks for a large output.
        assert!(context_overflow(
            bad_request,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 198157 + 32000 > 200000, decrease input length or `max_tokens` and try again"}}"#
        ));
        // Gemini, and the bare sentence some gateways send.
        assert!(context_overflow(
            bad_request,
            r#"{"error":{"code":400,"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).","status":"INVALID_ARGUMENT"}}"#
        ));
        assert!(context_overflow(
            bad_request,
            "Input is too long for requested model"
        ));
        // Cohere, and a server that only says the token limit was hit.
        assert!(context_overflow(
            bad_request,
            r#"{"message":"too many tokens: the total number of tokens must be <= 4096"}"#
        ));
        assert!(context_overflow(
            bad_request,
            r#"{"error":{"message":"the request exceeds the token limit"}}"#
        ));
        // The other statuses providers use for it.
        assert!(context_overflow(
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            r#"{"error":{"message":"input is too long"}}"#
        ));
        assert!(context_overflow(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"detail":"prompt is too long"}"#
        ));
        // Case does not matter, whatever the JSON uses.
        assert!(context_overflow(bad_request, "CONTEXT LENGTH EXCEEDED"));
        assert!(context_overflow(
            bad_request,
            "Maximum Context Length is 4096"
        ));
        assert!(too_long(
            "This model's Maximum Context Length is 4096 tokens"
        ));
    }

    #[test]
    fn an_ordinary_failure_is_not_an_overflow() {
        let bad_request = reqwest::StatusCode::BAD_REQUEST;
        assert!(!too_long(
            r#"{"error":{"message":"invalid model","type":"invalid_request_error"}}"#
        ));
        assert!(!too_long(
            r#"{"error":{"message":"missing required parameter: messages"}}"#
        ));
        assert!(!context_overflow(bad_request, "invalid model"));

        // A rate limit or an outage is not a refusal as too long, however
        // its body reads.
        assert!(!context_overflow(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"Rate limit reached: too many tokens per minute"}}"#
        ));
        assert!(!context_overflow(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "maximum context length exceeded"
        ));
        assert!(!context_overflow(
            reqwest::StatusCode::BAD_GATEWAY,
            "prompt is too long"
        ));
        assert!(!context_overflow(
            reqwest::StatusCode::UNAUTHORIZED,
            "the context length is not the problem"
        ));
        // Nor is a success, though `success` never asks about one.
        assert!(!context_overflow(
            reqwest::StatusCode::OK,
            "maximum context length"
        ));
        assert!(!too_long(""));
    }

    #[test]
    fn gemini_and_deepseek_wait_longer_for_the_headers() {
        let wait = |family| response_timeout(family).as_secs();
        assert_eq!(wait(Some("gemini-pro")), 600);
        assert_eq!(wait(Some("deepseek-flash")), 600);
        assert_eq!(wait(Some("kimi")), 300);
        assert_eq!(wait(None), 300);
    }

    #[test]
    fn a_spent_quota_is_told_from_a_throttle() {
        let too_many = reqwest::StatusCode::TOO_MANY_REQUESTS;
        let denial = |status, body: &str| Denial::of_body(status, body);

        assert_eq!(
            denial(too_many, r#"{"error":{"code":"insufficient_quota"}}"#),
            Some(Denial::Quota)
        );
        assert_eq!(
            denial(too_many, "Your package has expired"),
            Some(Denial::Quota)
        );
        assert_eq!(
            denial(too_many, "Monthly budget-exceeded"),
            Some(Denial::Quota)
        );
        assert_eq!(
            denial(too_many, "daily quota exceeded for this key"),
            Some(Denial::Quota)
        );
        // Throttles a wait lifts.
        assert_eq!(denial(too_many, "token_quota_exceeded"), None);
        assert_eq!(denial(too_many, "request rate limit exhausted"), None);
        assert_eq!(denial(too_many, "ratelimit exhausted"), None);
        assert_eq!(denial(too_many, "Rate-limit exhausted"), None);
        assert_eq!(denial(too_many, "Rate limit reached"), None);
        // The wording counts only on a 429; a code or a 402 on any.
        assert_eq!(
            denial(reqwest::StatusCode::BAD_REQUEST, "usage limit"),
            None
        );
        assert_eq!(
            denial(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"type":"error","error":{"type":"billing_error","message":"Your credit balance is too low"}}"#
            ),
            Some(Denial::Quota)
        );
        assert_eq!(
            denial(reqwest::StatusCode::PAYMENT_REQUIRED, ""),
            Some(Denial::Quota)
        );
    }

    #[test]
    fn a_content_policy_is_known_by_its_code_wherever_the_body_puts_it() {
        let denial = |body: &str| Denial::of_body(reqwest::StatusCode::BAD_REQUEST, body);
        assert_eq!(
            denial(
                r#"{"error":{"code":"content_filter","innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#
            ),
            Some(Denial::ContentPolicy {
                code: "content_filter".into()
            })
        );
        assert_eq!(
            denial(
                r#"{"error":{"message":"blocked","metadata":{"error_type":"content_policy_violation"}}}"#
            ),
            Some(Denial::ContentPolicy {
                code: "content_policy_violation".into()
            })
        );
        assert_eq!(
            denial(r#"{"response":{"error":{"code":"cyber_policy"}}}"#),
            Some(Denial::ContentPolicy {
                code: "cyber_policy".into()
            })
        );
        assert_eq!(denial(r#"{"error":{"code":"invalid_prompt"}}"#), None);
        assert_eq!(denial("the content policy is not the problem"), None);
    }

    /// A billing refusal that happens to say "token limit" is about the
    /// account, not the input, so it must not be compacted for.
    #[test]
    fn a_billing_error_naming_a_token_limit_is_not_an_overflow() {
        let billing = r#"{"error":{"message":"You have reached your token limit for this month. Update your billing details to continue.","type":"insufficient_quota","code":"billing_hard_limit_reached"}}"#;

        assert!(
            !context_overflow(reqwest::StatusCode::BAD_REQUEST, billing),
            "{billing}"
        );
    }
}

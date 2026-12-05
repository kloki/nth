//! Several endpoints behind one `Provider`. A model id is `provider/model`:
//! the prefix picks the endpoint, the rest goes on the wire. An id without
//! a known prefix goes whole to the default provider, so sessions saved
//! before there were several keep working. The catalogue then says which
//! protocol the model speaks there, and the endpoint's client for it takes
//! the request. ChatGPT is always among the endpoints, but runs only while
//! you are connected.

mod chatgpt;
mod endpoint;
mod images;
mod listing;

use std::path::PathBuf;

pub use endpoint::{EndpointConfig, Unavailable};
use futures::{FutureExt, future::BoxFuture, stream::BoxStream};
use nth_protocol::{BoxError, Listing, Provider, Request, Retry, StreamEvent};
use tokio::task::JoinHandle;

use self::endpoint::Endpoint;
use crate::{catalog::Snapshot, stream};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no provider has its API key set or is connected")]
    NoProviders,
    #[error("{id} is configured but {api_key_env} is not set")]
    Unavailable { id: String, api_key_env: String },
    /// An endpoint that signs in rather than with a key, as ChatGPT,
    /// while it is not connected.
    #[error(transparent)]
    Auth(#[from] nth_auth::Error),
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
}

pub struct Providers {
    /// Index of the endpoint a bare id goes to: the one the config's model
    /// names, else the first.
    default: usize,
    endpoints: Vec<Endpoint>,
    unavailable: Vec<Unavailable>,
    catalog: Snapshot,
    /// The catalogue fetch started with the providers, so the first
    /// request need not wait for it. Aborted when they drop; `Providers`
    /// is not `Clone`, so the handle has one owner.
    fetch: Option<JoinHandle<()>>,
}

impl Providers {
    /// `default_model` picks the default provider; a model of an
    /// unavailable provider is an error here rather than at the first turn.
    /// `cache` is where the catalogue is kept between runs, so one that
    /// starts offline still routes each model over its protocol.
    pub fn new(
        endpoints: Vec<EndpointConfig>,
        unavailable: Vec<Unavailable>,
        default_model: &str,
        cache: Option<PathBuf>,
    ) -> Result<Self, Error> {
        let http = crate::http::client()?;
        let catalog = Snapshot::new(http.clone(), cache);
        let mut providers = Self::build(endpoints, unavailable, default_model, http, catalog)?;
        providers.start_fetch();
        Ok(providers)
    }

    /// As `new`, but without the catalogue, never fetched nor read from a
    /// cache: what `nth context` and tests run on, which must send nothing
    /// but what they ask for. An endpoint with configured models lists
    /// them without a request.
    pub fn offline(
        endpoints: Vec<EndpointConfig>,
        unavailable: Vec<Unavailable>,
        default_model: &str,
    ) -> Result<Self, Error> {
        let http = crate::http::client()?;
        let catalog = Snapshot::none(http.clone());
        Self::build(endpoints, unavailable, default_model, http, catalog)
    }

    fn build(
        endpoints: Vec<EndpointConfig>,
        unavailable: Vec<Unavailable>,
        default_model: &str,
        http: reqwest::Client,
        catalog: Snapshot,
    ) -> Result<Self, Error> {
        let endpoints: Vec<_> = endpoints
            .into_iter()
            .map(|config| Endpoint::new(config, http.clone()))
            .collect();
        // A bare id goes to the first that can run now.
        let default = endpoints
            .iter()
            .position(|e| e.available().is_ok())
            .ok_or(Error::NoProviders)?;
        let mut providers = Self {
            default,
            endpoints,
            unavailable,
            catalog,
            fetch: None,
        };
        providers.default = providers.route(default_model)?.0;
        Ok(providers)
    }

    /// Fetches the catalogue in the background, and keeps trying while it
    /// fails. Without a runtime, as in a test, the first request fetches it
    /// instead, and a cached catalogue then serves for the rest of the run.
    fn start_fetch(&mut self) {
        self.fetch = tokio::runtime::Handle::try_current().ok().map(|runtime| {
            let catalog = self.catalog.clone();
            runtime.spawn(async move { catalog.refresh().await })
        });
    }

    /// The login the built-in ChatGPT endpoint signs with. Public for other
    /// crates' tests, which check that it is the process's one handle.
    #[doc(hidden)]
    pub fn chatgpt(&self) -> Option<&nth_auth::ChatGpt> {
        self.endpoints.iter().find_map(Endpoint::chatgpt)
    }

    /// `model` as `provider/model`, so a bare id shows and compares like the
    /// listed ones. An id this cannot route is returned as it is.
    pub fn qualify(&self, model: &str) -> String {
        match self.route(model) {
            Ok((i, wire)) => format!("{}/{wire}", self.endpoints[i].origin.id),
            Err(_) => model.to_string(),
        }
    }

    /// Whether `model` can run: an id of an unavailable provider cannot,
    /// nor one of ChatGPT's while it is not connected.
    pub fn check(&self, model: &str) -> Result<(), Error> {
        self.route(model).map(|_| ())
    }

    /// The endpoint `model` is for, and the id it knows the model by.
    fn route<'a>(&self, model: &'a str) -> Result<(usize, &'a str), Error> {
        if let Some((prefix, wire)) = model.split_once('/') {
            if let Some(i) = self.endpoints.iter().position(|e| e.origin.id == prefix) {
                self.endpoints[i].available()?;
                return Ok((i, wire));
            }
            if let Some(unavailable) = self.unavailable.iter().find(|u| u.id == prefix) {
                return Err(Error::Unavailable {
                    id: unavailable.id.clone(),
                    api_key_env: unavailable.api_key_env.clone(),
                });
            }
        }
        Ok((self.default, model))
    }
}

impl Drop for Providers {
    fn drop(&mut self) {
        if let Some(fetch) = &self.fetch {
            fetch.abort();
        }
    }
}

impl Provider for Providers {
    fn models(&self) -> BoxFuture<'_, Result<Listing, BoxError>> {
        async move {
            // Every endpoint at once, so one slow one does not delay the
            // others' start. One that cannot run now is left out, not
            // reported: ChatGPT not being connected is no failure.
            let listed = self
                .endpoints
                .iter()
                .filter(|e| e.available().is_ok())
                .map(|e| async { (e.origin.clone(), e.list(&self.catalog).await) });
            listing::merge(futures::future::join_all(listed).await).map_err(BoxError::from)
        }
        .boxed()
    }

    fn stream<'a>(
        &'a self,
        request: Request<'a>,
    ) -> BoxFuture<'a, Result<BoxStream<'static, Result<StreamEvent, BoxError>>, BoxError>> {
        async move {
            let (i, model) = self.route(request.model)?;
            self.endpoints[i]
                .stream(Request { model, ..request }, &self.catalog)
                .await
        }
        .boxed()
    }

    fn retry(&self, error: &BoxError) -> Option<Retry> {
        stream::retry_boxed(error)
    }

    fn unreachable(&self, error: &BoxError) -> Option<String> {
        stream::unreachable_boxed(error)
    }

    fn qualify(&self, model: &str) -> String {
        Providers::qualify(self, model)
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use nth_protocol::{AssistantMessage, Effort, Message, ToolCall};

    use super::*;
    use crate::{Credentials, catalog::Wire};

    fn endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.to_uppercase(),
            base_url: format!("https://{id}.test/v1"),
            credentials: Credentials::Key("key".into()),
            models: Vec::new(),
        }
    }

    fn unavailable() -> Vec<Unavailable> {
        vec![Unavailable {
            id: "muted".into(),
            api_key_env: "MUTED_API_KEY".into(),
        }]
    }

    fn providers(default_model: &str) -> Providers {
        Providers::new(
            vec![endpoint("lyceum"), endpoint("opencode")],
            unavailable(),
            default_model,
            None,
        )
        .expect("two providers")
    }

    #[tokio::test]
    async fn offline_providers_list_their_configured_models_without_a_request() {
        // `.test` never resolves, so a request for /models would fail the
        // listing rather than name the configured model.
        let providers = Providers::offline(
            vec![EndpointConfig {
                models: vec!["a".into()],
                ..endpoint("lyceum")
            }],
            Vec::new(),
            "",
        )
        .expect("one provider");

        let listing = providers.models().await.expect("lists");

        assert!(providers.fetch.is_none(), "no catalogue fetch started");
        let ids: Vec<_> = listing.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["lyceum/a"]);
        assert!(listing.failed.is_empty(), "{:?}", listing.failed);
    }

    #[test]
    fn the_prefix_picks_the_provider_and_the_rest_goes_on_the_wire() {
        let providers = providers("opencode/deepseek");
        assert_eq!(
            providers.route("lyceum/z-ai/glm-5.2").ok(),
            Some((0, "z-ai/glm-5.2"))
        );
        assert_eq!(providers.route("opencode/kimi").ok(), Some((1, "kimi")));
    }

    #[test]
    fn an_unknown_prefix_or_none_goes_whole_to_the_default() {
        let providers = providers("opencode/deepseek");
        assert_eq!(providers.route("deepseek").ok(), Some((1, "deepseek")));
        assert_eq!(
            providers.route("z-ai/glm-5.2").ok(),
            Some((1, "z-ai/glm-5.2"))
        );
        assert_eq!(providers.qualify("deepseek"), "opencode/deepseek");
        assert_eq!(providers.qualify("opencode/deepseek"), "opencode/deepseek");
        assert_eq!(providers.qualify("lyceum/glm"), "lyceum/glm");
        // What the front-ends hold, which must route as well.
        let provider: &dyn Provider = &providers;
        assert_eq!(provider.qualify("deepseek"), "opencode/deepseek");
    }

    #[test]
    fn a_bare_default_model_makes_the_first_provider_the_default() {
        let providers = providers("deepseek");
        assert_eq!(providers.route("deepseek").ok(), Some((0, "deepseek")));
    }

    #[test]
    fn an_overflow_is_never_retried() {
        let providers = providers("opencode/deepseek");
        let overflow: BoxError = Box::new(nth_protocol::ContextOverflow);
        assert_eq!(
            providers.retry(&overflow),
            None,
            "compacting, not retrying, is the fix"
        );
    }

    #[test]
    fn a_stream_error_is_retried_as_the_stream_says() {
        let providers = providers("opencode/deepseek");
        let cut: BoxError = Box::new(stream::Error::Incomplete);
        assert_eq!(providers.retry(&cut), Some(Retry { after: None }));
    }

    #[test]
    fn a_provider_without_its_key_refuses_its_models() {
        let providers = providers("opencode/deepseek");
        let error = providers.route("muted/glm").expect_err("no key");
        assert_eq!(
            error.to_string(),
            "muted is configured but MUTED_API_KEY is not set"
        );
        assert_eq!(providers.qualify("muted/glm"), "muted/glm");

        let error = Providers::new(vec![endpoint("lyceum")], Vec::new(), "x", None).err();
        assert!(error.is_none(), "a bare default is fine");
        let error =
            Providers::new(vec![endpoint("lyceum")], unavailable(), "muted/glm", None).err();
        assert!(matches!(error, Some(Error::Unavailable { .. })));
        assert!(matches!(
            Providers::new(Vec::new(), Vec::new(), "x", None).err(),
            Some(Error::NoProviders)
        ));
    }

    #[tokio::test]
    async fn the_catalogue_picks_the_protocol() {
        let catalog = serde_json::from_str(include_str!("../../tests/fixtures/models_dev.json"))
            .expect("valid fixture");
        let go = EndpointConfig {
            base_url: "https://opencode.ai/zen/go/v1/".into(),
            ..endpoint("opencode")
        };
        let providers = Providers::build(
            vec![endpoint("lyceum"), go],
            Vec::new(),
            "opencode/glm-5.3",
            reqwest::Client::new(),
            Snapshot::of(catalog),
        )
        .expect("two providers");
        let wire = async |model| {
            let (i, model) = providers.route(model).expect("routes");
            let catalog = providers.catalog.get().await;
            let (wire, known) = providers.endpoints[i].wire(catalog.as_deref(), model);
            (wire, known.and_then(|m| m.limit.as_ref()?.output))
        };

        assert_eq!(
            wire("opencode/minimax-m3").await,
            (Wire::Messages, Some(131_072))
        );
        assert_eq!(
            wire("opencode/grok-4.7").await,
            (Wire::Responses, Some(500_000))
        );
        assert_eq!(
            wire("glm-5.3").await,
            (Wire::ChatCompletions, Some(131_072))
        );
        assert_eq!(
            wire("opencode/unlisted").await,
            (Wire::ChatCompletions, None)
        );
        assert_eq!(
            wire("lyceum/minimax-m3").await,
            (Wire::ChatCompletions, Some(131_072)),
            "an endpoint the catalogue does not know borrows the model, not its wire"
        );
        assert_eq!(wire("lyceum/unlisted").await, (Wire::ChatCompletions, None));
    }

    #[tokio::test]
    async fn zen_grok_routes_and_continues_tool_calls_over_its_models_protocol() {
        for (model, responses) in [
            ("grok-4.7", true),
            ("grok-build-0.1", true),
            ("grok-code", false),
        ] {
            let fixture: &[u8] = if responses {
                include_bytes!("../../tests/fixtures/zen_responses.sse")
            } else {
                include_bytes!("../../tests/fixtures/go_stream.sse")
            };
            let (url, sent) = crate::testing::serve_once(fixture).await;
            let mut catalog: serde_json::Value =
                serde_json::from_str(include_str!("../../tests/fixtures/models_dev.json"))
                    .expect("valid fixture");
            // Keep the configured id distinct: only the URL can find Zen.
            catalog["opencode"]["api"] = serde_json::json!(url);
            let providers = Providers::build(
                vec![EndpointConfig {
                    base_url: url,
                    ..endpoint("zen")
                }],
                Vec::new(),
                "zen/grok-4.7",
                reqwest::Client::new(),
                Snapshot::of(serde_json::from_value(catalog).expect("valid catalogue")),
            )
            .expect("Zen configured");
            let call = ToolCall {
                id: "call_previous".into(),
                name: "read".into(),
                arguments: r#"{"filePath":"Cargo.toml"}"#.into(),
            };
            let messages = [
                Message::Assistant(AssistantMessage {
                    tool_calls: vec![call.clone()],
                    ..Default::default()
                }),
                Message::tool_result(call.id.clone(), "[workspace]"),
            ];
            let qualified = format!("zen/{model}");
            let events: Vec<_> = providers
                .stream(Request {
                    model: &qualified,
                    session_id: "ses_zen",
                    parent_session_id: None,
                    effort: Effort::XHigh,
                    messages: &messages,
                    tools: &[],
                })
                .await
                .expect("streams")
                .collect()
                .await;
            let events: Vec<_> = events.into_iter().map(|e| e.expect("valid SSE")).collect();
            let calls: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::ToolCall(call) => Some(call.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                calls,
                if responses {
                    vec![
                        ToolCall {
                            id: "call_y8Tp".into(),
                            ..call.clone()
                        },
                        ToolCall {
                            id: "call_xzh9".into(),
                            name: "glob".into(),
                            arguments: r#"{"pattern":"**/*.rs"}"#.into(),
                        },
                    ]
                } else {
                    vec![
                        ToolCall {
                            id: "call_a".into(),
                            ..call.clone()
                        },
                        ToolCall {
                            id: "call_b".into(),
                            name: "bash".into(),
                            arguments: r#"{"command":"ls"}"#.into(),
                        },
                    ]
                },
                "{model} parses tool calls through its selected protocol"
            );
            let (head, body) = sent.await.expect("a request");
            let body: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
            assert_eq!(body["model"], model, "the configured prefix is stripped");
            if responses {
                assert_eq!(head.lines().next(), Some("POST /responses HTTP/1.1"));
                assert_eq!(
                    body["input"],
                    serde_json::json!([
                        {"type": "function_call", "call_id": call.id,
                         "name": call.name, "arguments": call.arguments},
                        {"type": "function_call_output", "call_id": call.id,
                         "output": "[workspace]"},
                    ])
                );
                if model == "grok-4.7" {
                    assert_eq!(body["reasoning"]["effort"], "xhigh");
                } else {
                    assert!(body["reasoning"].get("effort").is_none(), "{body}");
                }
            } else {
                assert_eq!(head.lines().next(), Some("POST /chat/completions HTTP/1.1"));
                assert_eq!(
                    body["messages"],
                    serde_json::json!([
                        {"role": "assistant", "content": "", "tool_calls": [
                            {"id": call.id, "type": "function", "function": {
                                "name": call.name, "arguments": call.arguments,
                            }},
                        ]},
                        {"role": "tool", "tool_call_id": call.id, "content": "[workspace]"},
                    ])
                );
                assert!(body.get("reasoning_effort").is_none(), "{body}");
            }
        }
    }

    /// A ChatGPT login kept in `dir`, and its store to connect it with.
    fn chatgpt(dir: &tempfile::TempDir) -> (nth_auth::Store, nth_auth::ChatGpt) {
        let store = nth_auth::Store::at(dir.path().join("auth.json"));
        let chatgpt = nth_auth::ChatGpt::new(store.clone()).expect("a client");
        (store, chatgpt)
    }

    async fn connect(store: &nth_auth::Store) {
        let auth = nth_auth::OAuth {
            access: "access".into(),
            refresh: "refresh".into(),
            expires: u64::MAX,
            account_id: Some("account".into()),
            client_id: Some("oaiapp_issued".into()),
            id_token: None,
            scopes: Vec::new(),
        };
        store
            .save(nth_auth::ChatGpt::ID, &auth)
            .await
            .expect("saved");
    }

    /// OpenAI's entry with one model the subscription serves.
    fn openai() -> Snapshot {
        let catalog = serde_json::json!({
            "openai": {"npm": "@ai-sdk/openai", "models": {"gpt-5.5": {"reasoning": true}}},
        });
        Snapshot::of(serde_json::from_value(catalog).expect("a valid catalogue"))
    }

    /// OpenAI's model list, serving only `gpt-5.5`.
    const CHATGPT_MODELS: &[u8] = br#"{"models": [
        {"slug": "gpt-5.5", "visibility": "list", "supported_in_api": true}
    ]}"#;

    #[tokio::test]
    async fn chatgpt_runs_only_while_connected() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        let lyceum = EndpointConfig {
            models: vec!["glm".into()],
            ..endpoint("lyceum")
        };
        let (url, head) = crate::testing::serve_json(CHATGPT_MODELS).await;
        let chatgpt_endpoint = EndpointConfig {
            base_url: url,
            ..EndpointConfig::chatgpt(chatgpt)
        };
        let providers = Providers::build(
            vec![lyceum, chatgpt_endpoint],
            Vec::new(),
            "glm",
            reqwest::Client::new(),
            openai(),
        )
        .expect("lyceum runs");
        let ids = async || -> Vec<String> {
            let listing = providers.models().await.expect("listed");
            assert_eq!(listing.failed, [], "not connected is no failure");
            listing.models.into_iter().map(|m| m.id).collect()
        };

        let error = providers
            .check("chatgpt/gpt-5.5")
            .expect_err("not connected");
        assert_eq!(
            error.to_string(),
            "ChatGPT is not connected: run /connect or `nth connect`"
        );
        assert_eq!(ids().await, ["lyceum/glm"]);
        let request = Request {
            model: "chatgpt/gpt-5.5",
            session_id: "session",
            parent_session_id: None,
            effort: Default::default(),
            messages: &[],
            tools: &[],
        };
        let error = providers.stream(request).await.err().expect("refused");
        assert_eq!(providers.retry(&error), None, "connecting takes you");

        connect(&store).await;
        assert_eq!(
            providers.route("chatgpt/gpt-5.5").ok(),
            Some((1, "gpt-5.5"))
        );
        assert_eq!(ids().await, ["lyceum/glm", "chatgpt/gpt-5.5"]);
        assert_eq!(
            providers.route("glm").ok(),
            Some((0, "glm")),
            "still lyceum"
        );

        let (head, _) = head.await.expect("the list was asked");
        let head = head.to_lowercase();
        let lines: Vec<_> = head.lines().collect();
        assert_eq!(lines[0], "get /models http/1.1");
        assert!(
            lines.contains(&"authorization: bearer access"),
            "authorization in {head}"
        );
    }

    /// Providers whose one endpoint, ChatGPT at `base_url`, holds a login
    /// whose token must be refreshed at `issuer` first, kept in the temp dir
    /// handed back with them.
    async fn refreshing(issuer: &str, base_url: String) -> (tempfile::TempDir, Providers) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = nth_auth::Store::at(dir.path().join("auth.json"));
        let login = nth_auth::ChatGpt::with_issuer(store.clone(), issuer, 0).expect("a client");
        connect(&store).await;
        let mut auth = store
            .oauth(nth_auth::ChatGpt::ID)
            .await
            .expect("readable")
            .expect("connected");
        auth.expires = 0;
        store
            .save(nth_auth::ChatGpt::ID, &auth)
            .await
            .expect("saved");
        let providers = Providers::build(
            vec![EndpointConfig {
                base_url,
                ..EndpointConfig::chatgpt(login)
            }],
            Vec::new(),
            "chatgpt/gpt-5.5",
            reqwest::Client::new(),
            openai(),
        )
        .expect("connected");
        (dir, providers)
    }

    fn to_chatgpt() -> Request<'static> {
        Request {
            model: "chatgpt/gpt-5.5",
            session_id: "ses_1",
            parent_session_id: None,
            effort: Default::default(),
            messages: &[],
            tools: &[],
        }
    }

    /// What a ChatGPT request whose token must be refreshed first at
    /// `issuer` fails with: the error's text, and whether it is retried.
    /// The request never gets as far as its endpoint, which is not there.
    async fn refreshed_at(issuer: &str) -> (String, Option<Retry>) {
        let (_dir, providers) = refreshing(issuer, "http://127.0.0.1:1".into()).await;
        let error = providers.stream(to_chatgpt()).await.err().expect("refused");
        (error.to_string(), providers.retry(&error))
    }

    #[tokio::test]
    async fn a_refresh_that_fails_on_the_network_is_retried() {
        let (message, retry) = refreshed_at(&crate::testing::serve_reset().await).await;
        assert!(message.starts_with("token request failed:"), "{message}");
        assert_eq!(retry, Some(Retry { after: None }), "{message}");

        let (url, _) = crate::testing::serve_status(503, b"{}").await;
        let (message, retry) = refreshed_at(&url).await;
        assert_eq!(message, "token request answered 503: {}");
        assert_eq!(retry, Some(Retry { after: None }));

        let (url, _) = crate::testing::serve_status(429, b"{}").await;
        let (message, retry) = refreshed_at(&url).await;
        assert_eq!(message, "token request answered 429: {}");
        assert_eq!(retry, Some(Retry { after: None }), "a rate limit passes");
    }

    #[tokio::test]
    async fn a_retried_refresh_signs_the_request_once_it_works() {
        let (issuer, asked) = crate::testing::serve_many(vec![
            (503, b"{}"),
            (
                200,
                br#"{"access_token": "fresh", "refresh_token": "refresh-2", "expires_in": 3600}"#,
            ),
        ])
        .await;
        let (url, head) =
            crate::testing::serve_once(include_bytes!("../../tests/fixtures/zen_responses.sse"))
                .await;
        let (_dir, providers) = refreshing(&issuer, url).await;

        let error = providers.stream(to_chatgpt()).await.err().expect("refused");
        assert!(providers.retry(&error).is_some(), "{error}");
        let events: Vec<_> = providers
            .stream(to_chatgpt())
            .await
            .expect("refreshed this time")
            .collect()
            .await;

        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        let (head, _) = head.await.expect("a request");
        let head = head.to_lowercase();
        assert!(
            head.lines().any(|l| l == "authorization: bearer fresh"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn a_refresh_only_you_can_fix_is_never_retried() {
        let (url, _) = crate::testing::serve_status(400, br#"{"error":"invalid_grant"}"#).await;
        let (message, retry) = refreshed_at(&url).await;
        assert_eq!(
            message,
            "ChatGPT needs you to sign in again: run /connect or `nth connect`"
        );
        assert_eq!(retry, None);

        let (url, _) = crate::testing::serve_status(400, br#"{"error":"invalid_client"}"#).await;
        let (message, retry) = refreshed_at(&url).await;
        assert!(
            message.starts_with("token request answered 400:"),
            "{message}"
        );
        assert_eq!(retry, None);
    }

    #[tokio::test]
    async fn chatgpt_alone_runs_once_connected() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        let build = || {
            Providers::build(
                vec![EndpointConfig::chatgpt(chatgpt.clone())],
                Vec::new(),
                "",
                reqwest::Client::new(),
                openai(),
            )
        };
        assert!(matches!(build().err(), Some(Error::NoProviders)));

        connect(&store).await;
        let providers = build().expect("connected");
        assert_eq!(providers.qualify("gpt-5.5"), "chatgpt/gpt-5.5");
    }

    #[tokio::test]
    async fn chatgpt_requests_carry_only_the_token() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        connect(&store).await;
        let (url, head) =
            crate::testing::serve_once(include_bytes!("../../tests/fixtures/zen_responses.sse"))
                .await;
        let chatgpt_endpoint = EndpointConfig {
            base_url: url,
            ..EndpointConfig::chatgpt(chatgpt)
        };
        let providers = Providers::build(
            vec![chatgpt_endpoint],
            Vec::new(),
            "chatgpt/gpt-5.5",
            reqwest::Client::new(),
            openai(),
        )
        .expect("connected");

        let request = Request {
            model: "chatgpt/gpt-5.5",
            session_id: "ses_1",
            parent_session_id: None,
            effort: Default::default(),
            messages: &[],
            tools: &[],
        };
        let events: Vec<_> = providers
            .stream(request)
            .await
            .expect("streams")
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");

        let (head, _) = head.await.expect("a request");
        let head = head.to_lowercase();
        let lines: Vec<_> = head.lines().collect();
        assert_eq!(lines[0], "post /responses http/1.1", "over responses");
        assert!(lines.contains(&"authorization: bearer access"), "{head}");
        // The public API takes the token alone; the Codex backend's headers
        // are gone.
        for header in [
            "originator:",
            "chatgpt-account-id:",
            "session-id:",
            "thread-id:",
            "x-client-request-id:",
        ] {
            assert!(
                !lines.iter().any(|line| line.starts_with(header)),
                "{header} in {head}"
            );
        }
    }

    /// The body a one-system-prompt request sends to `endpoint` for
    /// `model`, over responses.
    async fn responses_body(
        endpoint: impl FnOnce(String) -> EndpointConfig,
        model: &str,
        catalog: Snapshot,
    ) -> serde_json::Value {
        let (url, sent) =
            crate::testing::serve_once(include_bytes!("../../tests/fixtures/zen_responses.sse"))
                .await;
        let providers = Providers::build(
            vec![endpoint(url)],
            Vec::new(),
            model,
            reqwest::Client::new(),
            catalog,
        )
        .expect("configured");
        let messages = [
            Message::System("You are nth.".into()),
            Message::User("Hi.".into()),
        ];
        let events: Vec<_> = providers
            .stream(Request {
                model,
                session_id: "ses_1",
                parent_session_id: None,
                effort: Default::default(),
                messages: &messages,
                tools: &[],
            })
            .await
            .expect("streams")
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let (head, body) = sent.await.expect("a request");
        assert!(head.starts_with("POST /responses "), "{head}");
        serde_json::from_str(&body).expect("JSON body")
    }

    #[tokio::test]
    async fn chatgpt_keeps_the_system_prompt_in_instructions() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        connect(&store).await;
        let endpoint = |url| EndpointConfig {
            base_url: url,
            ..EndpointConfig::chatgpt(chatgpt)
        };

        let body = responses_body(endpoint, "chatgpt/gpt-5.5", openai()).await;

        assert_eq!(body["instructions"], "You are nth.");
        assert_eq!(
            body["input"],
            serde_json::json!([
                {"role": "user", "content": [{"type": "input_text", "text": "Hi."}]},
            ])
        );
    }

    #[tokio::test]
    async fn a_configured_responses_provider_sends_the_system_prompt_as_a_developer_message() {
        let endpoint = |url| EndpointConfig {
            base_url: url,
            models: vec!["gpt-5.5".into()],
            ..endpoint("openai")
        };

        let body = responses_body(endpoint, "openai/gpt-5.5", openai()).await;

        assert!(body.get("instructions").is_none(), "{body}");
        assert_eq!(
            body["input"],
            serde_json::json!([
                {"role": "developer", "content": [{"type": "input_text", "text": "You are nth."}]},
                {"role": "user", "content": [{"type": "input_text", "text": "Hi."}]},
            ])
        );
    }

    #[tokio::test]
    async fn a_chatgpt_list_refused_leaves_chatgpt_failed() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        connect(&store).await;
        let lyceum = EndpointConfig {
            models: vec!["glm".into()],
            ..endpoint("lyceum")
        };
        let (url, _) = crate::testing::serve_status(401, br#"{"detail":"expired"}"#).await;
        let chatgpt_endpoint = EndpointConfig {
            base_url: url,
            ..EndpointConfig::chatgpt(chatgpt)
        };
        let providers = Providers::build(
            vec![lyceum, chatgpt_endpoint],
            Vec::new(),
            "glm",
            reqwest::Client::new(),
            openai(),
        )
        .expect("both run");

        let listing = providers.models().await.expect("lyceum listed");

        let ids: Vec<_> = listing.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["lyceum/glm"]);
        let failed: Vec<_> = listing
            .failed
            .iter()
            .map(|f| f.origin.id.as_str())
            .collect();
        assert_eq!(failed, [chatgpt::ID]);
    }

    /// The body ChatGPT is sent for `model` at `effort`, once its list
    /// said the model takes `listed`.
    async fn sent_to_chatgpt(model: &str, listed: &[Effort], effort: Effort) -> serde_json::Value {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (store, chatgpt) = chatgpt(&dir);
        connect(&store).await;
        let (url, sent) =
            crate::testing::serve_once(include_bytes!("../../tests/fixtures/zen_responses.sse"))
                .await;
        let chatgpt_endpoint = EndpointConfig {
            base_url: url,
            ..EndpointConfig::chatgpt(chatgpt)
        };
        let providers = Providers::build(
            vec![chatgpt_endpoint],
            Vec::new(),
            model,
            reqwest::Client::new(),
            openai(),
        )
        .expect("connected");
        providers.endpoints[0]
            .listed()
            .lock()
            .expect("listed lock poisoned")
            .insert(model.into(), listed.to_vec());

        let request = Request {
            model,
            session_id: "ses_1",
            parent_session_id: None,
            effort,
            messages: &[],
            tools: &[],
        };
        let events: Vec<_> = providers
            .stream(request)
            .await
            .expect("streams")
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let (_, body) = sent.await.expect("a request");
        serde_json::from_str(&body).expect("a json body")
    }

    #[tokio::test]
    async fn chatgpt_is_sent_the_efforts_its_list_offered() {
        let body = sent_to_chatgpt("gpt-5.5", &[Effort::Low, Effort::XHigh], Effort::XHigh).await;
        assert_eq!(
            body["reasoning"]["effort"], "xhigh",
            "listed, though the catalogue stops at high"
        );

        let body = sent_to_chatgpt("gpt-5.5", &[Effort::Low, Effort::XHigh], Effort::High).await;
        assert_eq!(body["reasoning"]["effort"], "xhigh", "snapped to the list");

        let body = sent_to_chatgpt("gpt-7", &[Effort::Low], Effort::Default).await;
        assert_eq!(
            body["reasoning"],
            serde_json::json!({"summary": "auto"}),
            "listed with efforts, so it reasons, though the catalogue does not know it"
        );
    }

    /// The head, lowercased, and the body of the one request `providers`
    /// sends for `model` on behalf of a subagent session of `parent`.
    async fn sent(
        id: &str,
        catalog: Snapshot,
        model: &str,
        parent: Option<&str>,
    ) -> (String, serde_json::Value) {
        let (url, sent) =
            crate::testing::serve_once(include_bytes!("../../tests/fixtures/go_stream.sse")).await;
        let providers = Providers::build(
            vec![EndpointConfig {
                base_url: url,
                ..endpoint(id)
            }],
            Vec::new(),
            model,
            reqwest::Client::new(),
            catalog,
        )
        .expect("one provider");
        let request = Request {
            model,
            session_id: "ses_1",
            parent_session_id: parent,
            effort: Default::default(),
            messages: &[],
            tools: &[],
        };
        let events: Vec<_> = providers
            .stream(request)
            .await
            .expect("streams")
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let (head, body) = sent.await.expect("a request");
        let body = serde_json::from_str(&body).expect("a json body");
        (head.to_lowercase(), body)
    }

    /// A catalogue of one provider, `id`, speaking chat completions.
    fn compatible(id: &str) -> Snapshot {
        let catalog = serde_json::json!({
            id: {"npm": "@ai-sdk/openai-compatible", "models": {"kimi-k3": {}}},
        });
        Snapshot::of(serde_json::from_value(catalog).expect("a valid catalogue"))
    }

    /// Gemini may send no headers for minutes while it thinks before a
    /// large tool call, and DeepSeek while a request waits in its queue, so
    /// their families wait twice as long as the rest.
    #[tokio::test(start_paused = true)]
    async fn slow_starting_families_wait_longer_for_the_headers() {
        for (family, wait) in [
            (Some("deepseek-pro"), 600),
            (Some("gemini-flash"), 600),
            (Some("kimi"), 300),
            (None, 300),
        ] {
            let url = crate::testing::serve_silent().await;
            let catalog = serde_json::json!({
                "lyceum": {
                    "npm": "@ai-sdk/openai-compatible",
                    "api": url,
                    "models": {"slow": {"family": family}},
                },
            });
            let providers = Providers::build(
                vec![EndpointConfig {
                    base_url: url,
                    ..endpoint("lyceum")
                }],
                Vec::new(),
                "lyceum/slow",
                reqwest::Client::new(),
                Snapshot::of(serde_json::from_value(catalog).expect("a valid catalogue")),
            )
            .expect("one provider");
            let request = Request {
                model: "lyceum/slow",
                session_id: "ses_1",
                parent_session_id: None,
                effort: Default::default(),
                messages: &[],
                tools: &[],
            };
            let start = tokio::time::Instant::now();
            // Free on the paused clock; fails a regression instead of hanging.
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(1200),
                providers.stream(request),
            )
            .await
            .expect("gave up within the deadline")
            .err()
            .expect("unanswered");

            assert_eq!(
                error.to_string(),
                format!("no response within {wait}s"),
                "{family:?}"
            );
            assert!(start.elapsed() >= std::time::Duration::from_secs(wait));
        }
    }

    #[tokio::test]
    async fn requests_carry_the_session_and_its_parent() {
        let (head, _) = sent(
            "lyceum",
            compatible("other"),
            "lyceum/kimi-k3",
            Some("ses_0"),
        )
        .await;
        let lines: Vec<_> = head.lines().collect();
        for header in [
            "x-opencode-session: ses_1",
            "x-opencode-session-id: ses_1",
            "x-opencode-parent-session-id: ses_0",
        ] {
            assert!(lines.contains(&header), "{header} in {head}");
        }

        let (head, _) = sent("lyceum", compatible("other"), "lyceum/kimi-k3", None).await;
        assert!(head.contains("x-opencode-session-id: ses_1"), "{head}");
        assert!(!head.contains("x-opencode-parent-session-id"), "{head}");
    }

    #[tokio::test]
    async fn only_a_provider_known_to_take_it_gets_a_cache_key() {
        let (_, body) = sent("moonshotai", compatible("moonshotai"), "kimi-k3", None).await;
        assert_eq!(body["prompt_cache_key"], "ses_1");

        let (_, body) = sent("lyceum", compatible("lyceum"), "kimi-k3", None).await;
        assert!(body.get("prompt_cache_key").is_none(), "{body}");
        let (_, body) = sent("moonshotai", compatible("other"), "kimi-k3", None).await;
        assert!(
            body.get("prompt_cache_key").is_none(),
            "an endpoint the catalogue does not know gets none"
        );
    }

    #[tokio::test]
    async fn dropping_the_providers_stops_the_catalogue_fetch() {
        // A server that accepts the connection and never answers, so the
        // fetch is still running when the providers drop.
        let server = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let url = format!("http://{}", server.local_addr().expect("bound"));
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();

        let mut providers = Providers::build(
            vec![endpoint("lyceum")],
            Vec::new(),
            "glm",
            reqwest::Client::new(),
            Snapshot::at(url, None),
        )
        .expect("one provider");
        providers.start_fetch();
        assert_eq!(metrics.num_alive_tasks(), before + 1, "the fetch runs");

        drop(providers);
        tokio::task::yield_now().await;
        assert_eq!(metrics.num_alive_tasks(), before, "the fetch is gone");
    }
}

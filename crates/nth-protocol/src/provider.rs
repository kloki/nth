use std::time::Duration;

use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};

use crate::{Message, ToolCall, ToolSpec};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A provider refused a request because the conversation no longer fits the
/// model's context window. The loop downcasts a failed step's error to this
/// to compact and replay the prompt instead of failing the turn; the wires
/// produce it in a later change.
#[derive(Debug)]
pub struct ContextOverflow;

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the conversation exceeds the model's context window")
    }
}

impl std::error::Error for ContextOverflow {}

/// What a provider says about an error it produced: whether another attempt
/// could work, and the server's `Retry-After` when it sent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// The server asked to wait this long first, instead of the backoff.
    pub after: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// Per request rather than per provider, so a session can switch models
    /// without rebuilding its client.
    pub model: &'a str,
    /// Per request too, so one client serves successive sessions. It must
    /// stay stable within a conversation: Go routes and caches prompts on it.
    pub session_id: &'a str,
    /// The session that started this one, for a subagent's requests.
    pub parent_session_id: Option<&'a str>,
    pub effort: Effort,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

/// A model and the effort it runs at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Llm {
    pub model: String,
    pub effort: Effort,
}

/// A model with what the front-end's listing says of it: the limits that
/// size a compaction trigger, whether it takes images and what it costs.
/// What a session, its subagents and its clerk each run on.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSettings {
    pub llm: Llm,
    pub context_window: Option<u64>,
    pub max_output: Option<u64>,
    /// Unknown counts as yes: the providers still turn an image into a note
    /// for a model that takes none.
    pub takes_images: bool,
    /// What its model costs, when the listing says; `None` prices it by the
    /// front-end's live listing at display time.
    pub cost: Option<Cost>,
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self::bare(Llm::default())
    }
}

impl ModelSettings {
    /// `llm` before a listing has said anything of its model.
    pub fn bare(llm: Llm) -> ModelSettings {
        ModelSettings {
            llm,
            context_window: None,
            max_output: None,
            takes_images: true,
            cost: None,
        }
    }

    /// `llm` with what `listing` says of its model; a model it does not
    /// name stays bare, since a window borrowed from elsewhere would fire
    /// its compaction at the wrong point.
    pub fn sized(llm: Llm, listing: &Listing) -> ModelSettings {
        let Some(info) = listing.get(&llm.model) else {
            return ModelSettings::bare(llm);
        };
        ModelSettings {
            context_window: info.context,
            max_output: info.output,
            takes_images: info.takes_images.unwrap_or(true),
            cost: info.cost,
            llm,
        }
    }
}

/// How hard a reasoning model thinks before it answers. The levels are
/// models.dev's; a model takes only some of them (`ModelInfo::efforts`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// Leaves the choice to the model, for endpoints that reject the field.
    #[default]
    Default,
    /// Asks the model not to think, where it can be told so.
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    /// Every level, least thinking first after `Default`.
    pub const ALL: [Effort; 8] = [
        Effort::Default,
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Effort::Default => "default",
            Effort::None => "none",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// The level named `name` on the wire, if nth knows it.
    pub fn from_name(name: &str) -> Option<Effort> {
        Self::ALL.into_iter().find(|e| e.name() == name)
    }

    /// The value to send, if any.
    pub fn wire(self) -> Option<&'static str> {
        (self != Effort::Default).then(|| self.name())
    }

    /// The level of `allowed` closest to this one, rounding up on a tie, so
    /// a model is never sent a level it refuses. `Default` always stays, and
    /// is all a model without levels can be sent.
    pub fn nearest(self, allowed: &[Effort]) -> Effort {
        if self == Effort::Default || allowed.contains(&self) {
            return self;
        }
        let at = self.index();
        allowed
            .iter()
            .copied()
            .filter(|&e| e != Effort::Default)
            .min_by_key(|e| {
                let i = e.index();
                // Below comes after above at the same distance.
                (i.abs_diff(at), i < at)
            })
            .unwrap_or(Effort::Default)
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&e| e == self).unwrap_or(0)
    }
}

/// What a provider adds to the text of a reply cut at the output token
/// limit, before [`StreamEvent::Cut`], so the model and the user see why
/// it stops; with `_WITH_CALLS`, that its partial tool calls were dropped.
pub const CUT_NOTE: &str = "[reply cut at the output token limit]";
pub const CUT_NOTE_WITH_CALLS: &str =
    "[reply cut at the output token limit; its tool calls were dropped]";

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    /// Emitted once the call's arguments are complete.
    ToolCall(ToolCall),
    Usage(Usage),
    /// The reply stopped at the model's output token limit, after the note
    /// saying so. The loop asks the model to go on, since a cut reply is
    /// rarely the answer it meant to give. A cut reply's tool calls never
    /// arrive, their arguments being partial; `calls_dropped` says it had
    /// some, so the model knows to send them again.
    Cut {
        calls_dropped: bool,
    },
}

/// Tokens one model reply used, as the provider reports them; added up,
/// what several used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Everything sent: system prompt, history and tool results.
    pub input: u64,
    pub output: u64,
    /// Of `input`, what was read from the provider's prompt cache; `None`
    /// when the provider did not say, which is not the same as none.
    pub cache_read: Option<u64>,
    /// Of `input`, what was written to the prompt cache; `None` when the
    /// provider did not say.
    pub cache_write: Option<u64>,
    /// Of `output`, the tokens spent thinking; `None` when the provider did
    /// not say, which is not the same as none.
    pub reasoning: Option<u64>,
}

impl Usage {
    /// How much of the context window the conversation now fills: the
    /// reply becomes history for the next request.
    pub fn context(self) -> u64 {
        self.input + self.output
    }

    /// The share of `input` read from the cache, from 0 to 1; `None` when
    /// the provider did not say or nothing was sent.
    pub fn cached_share(self) -> Option<f64> {
        let read = self.cache_read?;
        (self.input > 0).then(|| (read as f64 / self.input as f64).min(1.0))
    }

    /// The share of `output` spent thinking, from 0 to 1; `None` when the
    /// provider did not say or nothing was written.
    pub fn reasoning_share(self) -> Option<f64> {
        let reasoning = self.reasoning?;
        (self.output > 0).then(|| (reasoning as f64 / self.output as f64).min(1.0))
    }
}

/// A cache count the provider left out adds nothing, but a sum stays
/// `None` only while none of its parts was reported.
impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        self.input += other.input;
        self.output += other.output;
        self.cache_read = add(self.cache_read, other.cache_read);
        self.cache_write = add(self.cache_write, other.cache_write);
        self.reasoning = add(self.reasoning, other.reasoning);
    }
}

/// What a model costs in dollars per million tokens, as models.dev lists
/// it. A cache price it leaves out is billed as plain input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl Cost {
    /// What `usage` costs at these prices, in dollars.
    pub fn price(&self, usage: Usage) -> f64 {
        let read = usage.cache_read.unwrap_or(0);
        let write = usage.cache_write.unwrap_or(0);
        let fresh = usage.input.saturating_sub(read + write);
        let millions = |tokens: u64, rate: f64| tokens as f64 * rate / 1e6;
        millions(fresh, self.input)
            + millions(read, self.cache_read.unwrap_or(self.input))
            + millions(write, self.cache_write.unwrap_or(self.input))
            + millions(usage.output, self.output)
    }

    /// What the cache read saved against billing it as plain input, in
    /// dollars; `0` when the model has no cheaper cache price.
    pub fn saved(&self, usage: Usage) -> f64 {
        let read = usage.cache_read.unwrap_or(0);
        let cached = self.cache_read.unwrap_or(self.input);
        (read as f64 * (self.input - cached).max(0.0)) / 1e6
    }
}

/// The provider a model is served by, when the `Provider` fronts several.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Origin {
    /// The config's key for it, and the prefix of its models' ids.
    pub id: String,
    /// What a listing shows.
    pub name: String,
}

/// A model a provider can serve, with limits when they are known.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelInfo {
    /// What a session names: `provider/model` when the model has an origin,
    /// else the id the endpoint knows it by.
    pub id: String,
    pub name: Option<String>,
    /// The largest prompt the model takes, in tokens: the smaller of its
    /// input limit and its context window, which also holds the reply.
    /// Compaction reads it as the usable input window.
    pub context: Option<u64>,
    /// Maximum output tokens.
    pub output: Option<u64>,
    /// The efforts it takes, least first; none when there is nothing to
    /// pick.
    pub efforts: Vec<Effort>,
    pub origin: Option<Origin>,
    /// What it costs, when the catalogue says.
    pub cost: Option<Cost>,
    /// Whether it takes images, as the read tool shows them; `None` for a
    /// model nothing is known about.
    pub takes_images: Option<bool>,
}

/// What listing the models gave: the models, and the providers that could
/// not be asked, so a wrong key shows up rather than a missing group.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Listing {
    pub models: Vec<ModelInfo>,
    pub failed: Vec<Failed>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failed {
    pub origin: Origin,
    pub error: String,
}

impl From<Vec<ModelInfo>> for Listing {
    fn from(models: Vec<ModelInfo>) -> Self {
        Self {
            models,
            failed: Vec::new(),
        }
    }
}

impl Listing {
    /// The entry for `model`, by the id a session names it with.
    pub fn get(&self, model: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == model)
    }

    /// What `model` costs, when the catalogue says.
    pub fn cost_of(&self, model: &str) -> Option<Cost> {
        self.get(model)?.cost
    }
}

impl ModelInfo {
    /// The id the endpoint knows the model by: `id` without the origin's
    /// prefix. The one place that knows the two are joined by a `/`.
    pub fn wire_id(&self) -> &str {
        match &self.origin {
            Some(origin) => self
                .id
                .strip_prefix(origin.id.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(&self.id),
            None => &self.id,
        }
    }

    /// The context window, formatted (`1M`), when known.
    pub fn context_limit(&self) -> Option<String> {
        self.context.map(tokens)
    }

    /// The output limit, formatted (`128k`), when known.
    pub fn output_limit(&self) -> Option<String> {
        self.output.map(tokens)
    }

    /// The known limits, such as `1M ctx · 128k out`; empty when none are.
    pub fn limits(&self) -> String {
        [
            self.context_limit().map(|n| format!("{n} ctx")),
            self.output_limit().map(|n| format!("{n} out")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

/// A token count, rounded to the nearest, with a decimal only where a
/// window like 1.5M would otherwise read as 1M. A count that rounds to a
/// thousand k is shown in M, never as `1000k`.
fn tokens(n: u64) -> String {
    match n {
        999_500.. => match (n + 50_000) / 100_000 {
            tenths if tenths % 10 == 0 => format!("{}M", tenths / 10),
            tenths => format!("{}.{}M", tenths / 10, tenths % 10),
        },
        1_000.. => format!("{}k", (n + 500) / 1_000),
        _ => n.to_string(),
    }
}

pub trait Provider: Send + Sync {
    /// Only models this provider can actually talk to. An error means
    /// nothing could be listed; a provider fronting several reports the
    /// ones that failed in the listing.
    fn models(&self) -> BoxFuture<'_, Result<Listing, BoxError>>;

    fn stream<'a>(
        &'a self,
        request: Request<'a>,
    ) -> BoxFuture<'a, Result<BoxStream<'static, Result<StreamEvent, BoxError>>, BoxError>>;

    /// Whether `error`, one this provider produced, may be retried, with the
    /// server's `Retry-After` when it gave one. The default never retries.
    fn retry(&self, error: &BoxError) -> Option<Retry> {
        let _ = error;
        None
    }

    /// The host `error`, one [`Provider::retry`] retries, says this machine
    /// has no network path to: its name did not resolve, or there is no
    /// route or interface to it. The loop retries such a failure on a
    /// budget of its own, much longer than the general one, since the
    /// outage behind it (a dropped VPN, a router restarting, a laptop
    /// between networks) outlasts that. The default never says so.
    fn unreachable(&self, error: &BoxError) -> Option<String> {
        let _ = error;
        None
    }

    /// `model` as the listing names it, so an id written by hand (an
    /// agent's frontmatter, a saved session) shows and compares like a
    /// picked one. The default, for a provider fronting one endpoint,
    /// leaves it as it is.
    fn qualify(&self, model: &str) -> String {
        model.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_bills_cache_reads_and_writes_at_their_own_rates() {
        let cost = Cost {
            input: 2.0,
            output: 10.0,
            cache_read: Some(0.2),
            cache_write: None,
        };
        let usage = Usage {
            input: 1_000_000,
            output: 100_000,
            cache_read: Some(800_000),
            cache_write: Some(100_000),
            reasoning: None,
        };
        // 100k fresh and 100k written at 2, 800k read at 0.2, 100k out at 10.
        let price = cost.price(usage);
        assert!((price - (0.2 + 0.2 + 0.16 + 1.0)).abs() < 1e-9, "{price}");
    }

    #[test]
    fn a_cache_saving_is_the_read_billed_at_its_cheaper_rate() {
        let cost = Cost {
            input: 2.0,
            output: 10.0,
            cache_read: Some(0.2),
            cache_write: None,
        };
        let usage = Usage {
            input: 1_000_000,
            cache_read: Some(800_000),
            ..Usage::default()
        };
        // 800k read at 0.2 instead of 2.0.
        assert!(
            (cost.saved(usage) - 1.44).abs() < 1e-9,
            "{}",
            cost.saved(usage)
        );

        // A model with no cheaper cache price saves nothing.
        let plain = Cost {
            input: 2.0,
            ..Cost::default()
        };
        assert_eq!(plain.saved(usage), 0.0);
    }

    #[test]
    fn a_reasoning_count_stays_unknown_until_one_is_reported() {
        let mut sum = Usage {
            output: 10,
            ..Usage::default()
        };
        sum += Usage {
            output: 10,
            ..Usage::default()
        };
        assert_eq!(sum.reasoning, None);
        sum += Usage {
            output: 10,
            reasoning: Some(6),
            ..Usage::default()
        };
        assert_eq!(sum.reasoning, Some(6));
    }

    #[test]
    fn reasoning_is_a_share_of_output() {
        let usage = Usage {
            output: 100,
            reasoning: Some(40),
            ..Usage::default()
        };
        assert_eq!(usage.reasoning_share(), Some(0.4));
        assert_eq!(Usage::default().reasoning_share(), None);
    }

    #[test]
    fn an_effort_snaps_to_the_nearest_allowed_level() {
        use Effort::*;
        assert_eq!(Low.nearest(&[High, Max]), High);
        assert_eq!(Max.nearest(&[Low, Medium, High]), High);
        assert_eq!(Medium.nearest(&[Low, High]), High, "a tie rounds up");
        assert_eq!(High.nearest(&[Low, High]), High);
        assert_eq!(Default.nearest(&[Max]), Default);
        assert_eq!(High.nearest(&[]), Default, "nothing to send");
        assert_eq!(Default.wire(), Option::None);
        assert_eq!(XHigh.wire(), Some("xhigh"));
        assert_eq!(Effort::from_name("minimal"), Some(Minimal));
        assert_eq!(Effort::from_name("ultra"), Option::None);
    }

    #[test]
    fn limits_show_what_is_known() {
        let model = ModelInfo {
            id: "m".into(),
            name: None,
            context: Some(1_000_000),
            output: Some(131_072),
            efforts: vec![Effort::High],
            origin: None,
            cost: None,
            takes_images: None,
        };
        assert_eq!(model.limits(), "1M ctx · 131k out");
        let unknown = ModelInfo {
            context: None,
            output: None,
            ..model.clone()
        };
        assert_eq!(unknown.limits(), "");
        let odd = ModelInfo {
            context: Some(1_500_000),
            output: Some(800),
            ..model.clone()
        };
        assert_eq!(odd.limits(), "1.5M ctx · 800 out");
        let rounded = ModelInfo {
            context: Some(1_048_576),
            output: Some(65_536),
            ..model
        };
        assert_eq!(rounded.limits(), "1M ctx · 66k out");
    }

    #[test]
    fn a_count_that_rounds_to_a_thousand_k_reads_as_one_m() {
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(999_499), "999k");
        assert_eq!(tokens(999_500), "1M");
        assert_eq!(tokens(999_999), "1M");
        assert_eq!(tokens(1_000_000), "1M");
    }

    #[test]
    fn the_wire_id_drops_the_origin_prefix_only() {
        let bare = ModelInfo {
            id: "z-ai/glm-5.2".into(),
            name: None,
            context: None,
            output: None,
            efforts: Vec::new(),
            origin: None,
            cost: None,
            takes_images: None,
        };
        assert_eq!(bare.wire_id(), "z-ai/glm-5.2");
        let served = ModelInfo {
            id: "lyceum/z-ai/glm-5.2".into(),
            origin: Some(Origin {
                id: "lyceum".into(),
                name: "Lyceum".into(),
            }),
            ..bare.clone()
        };
        assert_eq!(served.wire_id(), "z-ai/glm-5.2");
        let mismatched = ModelInfo {
            id: "lyceumx".into(),
            ..served
        };
        assert_eq!(mismatched.wire_id(), "lyceumx", "no slash, so no prefix");
    }

    #[test]
    fn sized_leaves_an_unlisted_model_unsized() {
        let cost = Cost {
            input: 1.0,
            output: 2.0,
            cache_read: None,
            cache_write: None,
        };
        let listing = Listing::from(vec![ModelInfo {
            id: "zen/a".into(),
            name: None,
            context: Some(200_000),
            output: Some(64_000),
            efforts: Vec::new(),
            origin: None,
            cost: Some(cost),
            takes_images: Some(false),
        }]);
        let llm = |model: &str| Llm {
            model: model.into(),
            effort: Effort::High,
        };

        let listed = ModelSettings::sized(llm("zen/a"), &listing);
        assert_eq!(
            listed,
            ModelSettings {
                llm: llm("zen/a"),
                context_window: Some(200_000),
                max_output: Some(64_000),
                takes_images: false,
                cost: Some(cost),
            }
        );

        let unlisted = ModelSettings::sized(llm("zen/b"), &listing);
        assert_eq!(unlisted, ModelSettings::bare(llm("zen/b")));
        assert!(unlisted.takes_images, "unknown counts as taking images");
    }
}

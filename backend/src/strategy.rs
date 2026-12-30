//! Built-in route candidate ordering strategies.
//!
//! Every strategy only reorders the candidate list; the shared failover loop
//! still walks the ordered list under the per-request attempt budget (which may
//! be unlimited — 0 retries all candidates in rounds), so a strategy's preferred
//! candidate failing always falls back to the rest.
//! `priority` keeps the saved order (and any plugin `relay.strategy` output).

use rand::Rng;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Strategy applied when a route is created without one.
pub const DEFAULT_STRATEGY: &str = "conversation-sticky";

/// Wire identifiers, in UI display order.
pub const STRATEGY_IDS: [&str; 11] = [
    DEFAULT_STRATEGY,
    "priority",
    "weighted",
    "round-robin",
    "random",
    "p2c",
    "least-used",
    "cost-optimized",
    "latency",
    "context-fit",
    "sticky",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Saved order until a conversation's request succeeds, then that
    /// conversation keeps its successful candidate first until it fails.
    ConversationSticky,
    /// Saved order; drain the first candidate before the next.
    Priority,
    /// Weighted random order without replacement (weight per candidate).
    Weighted,
    /// Rotate the saved order by a per-route cursor: 1→2→3→4→1.
    RoundRobin,
    /// Uniform random order without replacement.
    Random,
    /// Pick two random candidates, serve the one with less inflight load.
    P2c,
    /// Lowest inflight upstream load first.
    LeastUsed,
    /// Cheapest configured price per candidate first; unpriced last.
    CostOptimized,
    /// Lowest observed latency (EWMA of time-to-first-byte) first.
    Latency,
    /// Smallest known context window that fits the request first (Model
    /// Plaza metadata); unknown-context candidates next, too-small last.
    ContextFit,
    /// Last known good candidate for this route first.
    Sticky,
}

/// Identity of one conversation for `Strategy::ConversationSticky`. The
/// gateway is stateless — every turn resends the whole history — so a
/// conversation is recognised by its first user message, scoped to the
/// client key and route that serve it. `None` for requests without user
/// text (they always take the saved order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Conversation {
    client_key_id: i64,
    route_id: i64,
    first_message: u64,
}

impl Conversation {
    pub fn new(
        client_key_id: i64,
        route_id: i64,
        request: &crate::protocol::ChatRequest,
    ) -> Option<Self> {
        let first = request
            .messages
            .iter()
            .find(|message| message.role == crate::protocol::Role::User)?;
        if first.text.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&first.text, &mut hasher);
        Some(Self {
            client_key_id,
            route_id,
            first_message: std::hash::Hasher::finish(&hasher),
        })
    }
}

impl Strategy {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            DEFAULT_STRATEGY => Self::ConversationSticky,
            "priority" => Self::Priority,
            "weighted" => Self::Weighted,
            "round-robin" => Self::RoundRobin,
            "random" => Self::Random,
            "p2c" => Self::P2c,
            "least-used" => Self::LeastUsed,
            "cost-optimized" => Self::CostOptimized,
            "latency" => Self::Latency,
            "context-fit" => Self::ContextFit,
            "sticky" => Self::Sticky,
            _ => return None,
        })
    }
}

/// In-memory routing telemetry. Reset on restart by design: strategies fall
/// back to neutral ordering when no samples exist yet.
#[derive(Default)]
pub struct RoutingStats {
    inner: Mutex<StatsInner>,
}

#[derive(Default)]
struct StatsInner {
    /// Concurrent upstream calls per provider.
    inflight: HashMap<i64, u32>,
    /// EWMA of time-to-first-byte with failure penalties per (provider, model).
    ewma_ms: HashMap<(i64, String), f64>,
    /// Per-route round-robin cursor.
    cursors: HashMap<i64, usize>,
    /// Last successful (provider, model) per route.
    last_good: HashMap<i64, (i64, String)>,
    /// Last successful (provider, model) per conversation, with the time
    /// of that success for idle expiry.
    conversations: HashMap<Conversation, ((i64, String), Instant)>,
}

/// A conversation memory that has not been refreshed for this long is dropped.
const CONVERSATION_TTL: Duration = Duration::from_secs(30 * 60);
/// Upper bound on remembered conversations; the idlest is evicted first.
const MAX_CONVERSATIONS: usize = 10_000;

/// Latency sample charged for failed attempts so broken candidates sink
/// below healthy ones without permanently excluding them.
const FAILURE_PENALTY_MS: f64 = 5_000.0;
const EWMA_ALPHA: f64 = 0.3;

impl RoutingStats {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn enter(&self, provider_id: i64) {
        let mut inner = self.inner.lock().unwrap();
        *inner.inflight.entry(provider_id).or_default() += 1;
    }

    pub fn leave(&self, provider_id: i64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(count) = inner.inflight.get_mut(&provider_id) {
            *count = count.saturating_sub(1);
        }
    }

    /// RAII inflight slot: held until the upstream response is fully
    /// consumed (JSON body or SSE stream end), released on every early
    /// return and on client disconnect.
    pub fn inflight_slot(self: &Arc<Self>, provider_id: i64) -> InflightGuard {
        self.enter(provider_id);
        InflightGuard {
            stats: Arc::clone(self),
            provider_id,
        }
    }

    /// Records a finished attempt: latency EWMA for every outcome, sticky
    /// last-good only on success.
    pub fn record(
        &self,
        route_id: i64,
        provider_id: i64,
        model: &str,
        success: bool,
        latency_ms: i64,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let sample = if success {
            latency_ms.max(0) as f64
        } else {
            FAILURE_PENALTY_MS
        };
        let entry = inner
            .ewma_ms
            .entry((provider_id, model.to_string()))
            .or_insert(sample);
        let updated = EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * *entry;
        // A fixed failure penalty must never make a slow candidate look faster.
        if success || updated > *entry {
            *entry = updated;
        }
        if success {
            inner
                .last_good
                .insert(route_id, (provider_id, model.to_string()));
        }
    }

    /// Remembers the last successful candidate until it fails or is replaced.
    pub fn record_conversation(
        &self,
        conversation: Option<Conversation>,
        provider_id: i64,
        model: &str,
        success: bool,
    ) {
        let Some(conversation) = conversation else {
            return;
        };
        let mut inner = self.inner.lock().unwrap();
        if !success {
            // A late failure must not evict another candidate that took over.
            if let Some(((last_provider, last_model), _)) = inner.conversations.get(&conversation)
                && *last_provider == provider_id
                && last_model == model
            {
                inner.conversations.remove(&conversation);
            }
            return;
        }
        if inner.conversations.len() >= MAX_CONVERSATIONS
            && !inner.conversations.contains_key(&conversation)
        {
            inner
                .conversations
                .retain(|_, (_, at)| at.elapsed() < CONVERSATION_TTL);
            if inner.conversations.len() >= MAX_CONVERSATIONS
                && let Some(idlest) = inner
                    .conversations
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(key, _)| *key)
            {
                inner.conversations.remove(&idlest);
            }
        }
        inner.conversations.insert(
            conversation,
            ((provider_id, model.to_string()), Instant::now()),
        );
    }

    fn inflight(&self, provider_id: i64) -> u32 {
        self.inner
            .lock()
            .unwrap()
            .inflight
            .get(&provider_id)
            .copied()
            .unwrap_or(0)
    }

    fn ewma(&self, provider_id: i64, model: &str) -> Option<f64> {
        self.inner
            .lock()
            .unwrap()
            .ewma_ms
            .get(&(provider_id, model.to_string()))
            .copied()
    }

    fn next_cursor(&self, route_id: i64, len: usize) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let cursor = inner.cursors.entry(route_id).or_default();
        let current = *cursor % len.max(1);
        *cursor = current + 1;
        current
    }

    fn last_good(&self, route_id: i64) -> Option<(i64, String)> {
        self.inner.lock().unwrap().last_good.get(&route_id).cloned()
    }

    /// The candidate that last served this conversation, while the memory is
    /// fresh; an expired memory is dropped on read.
    fn conversation_good(&self, conversation: Conversation) -> Option<(i64, String)> {
        let mut inner = self.inner.lock().unwrap();
        match inner.conversations.get(&conversation) {
            Some((last, at)) if at.elapsed() < CONVERSATION_TTL => Some(last.clone()),
            Some(_) => {
                inner.conversations.remove(&conversation);
                None
            }
            None => None,
        }
    }
}

pub struct InflightGuard {
    stats: Arc<RoutingStats>,
    provider_id: i64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.stats.leave(self.provider_id);
    }
}

/// Per-request inputs the ordering needs beyond the candidate list.
pub struct OrderContext<'a> {
    pub route_id: i64,
    /// The conversation this request belongs to, for strategies with a
    /// conversation memory; `None` otherwise.
    pub conversation: Option<Conversation>,
    /// Configured channel prices (micros per token), only priced entries.
    pub prices: &'a HashMap<(i64, String), (i64, i64)>,
    /// Known context windows from synced Model Plaza metadata.
    pub contexts: &'a HashMap<String, i64>,
    /// Rough input-token estimate of the inbound request.
    pub estimated_tokens: i64,
}

/// Plugin output identifies candidates only by provider and model. Match
/// equal entries in saved order and give extra copies the default weight.
pub(crate) fn candidate_weights<'a>(
    saved: &[(i64, String)],
    weights: &'a [i64],
    candidates: &[(i64, String)],
) -> Cow<'a, [i64]> {
    if candidates == saved {
        return Cow::Borrowed(weights);
    }
    let mut remaining: HashMap<_, Vec<i64>> = HashMap::new();
    for (candidate, &weight) in saved.iter().zip(weights).rev() {
        remaining.entry(candidate).or_default().push(weight);
    }
    Cow::Owned(
        candidates
            .iter()
            .map(|candidate| remaining.get_mut(candidate).and_then(Vec::pop).unwrap_or(1))
            .collect(),
    )
}

fn weighted_position(pool: &[(usize, i64)], mut draw: i64) -> usize {
    for (position, (_, weight)) in pool.iter().enumerate() {
        if draw < *weight {
            return position;
        }
        draw -= weight;
    }
    pool.len() - 1
}

/// Reorders `candidates` per the route's strategy. Unknown strategy strings
/// behave as `priority` (saved order). Weights are parallel to candidates.
pub fn order(
    strategy: &str,
    route_id: i64,
    candidates: &[(i64, String)],
    weights: &[i64],
    stats: &RoutingStats,
    context: &OrderContext<'_>,
) -> Vec<(i64, String)> {
    let Some(strategy) = Strategy::parse(strategy) else {
        return candidates.to_vec();
    };
    order_with(
        strategy,
        route_id,
        candidates,
        weights,
        stats,
        context,
        &mut rand::rng(),
    )
}

fn order_with(
    strategy: Strategy,
    route_id: i64,
    candidates: &[(i64, String)],
    weights: &[i64],
    stats: &RoutingStats,
    context: &OrderContext<'_>,
    rng: &mut impl Rng,
) -> Vec<(i64, String)> {
    if candidates.len() <= 1 || strategy == Strategy::Priority {
        return candidates.to_vec();
    }
    let mut ordered = candidates.to_vec();
    match strategy {
        Strategy::Priority => {}
        Strategy::Weighted => {
            // Weighted sampling without replacement: repeatedly draw one
            // candidate proportional to its weight, then remove it.
            let mut pool: Vec<(usize, i64)> = candidates
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    (
                        index,
                        weights.get(index).copied().unwrap_or(1).clamp(1, 100),
                    )
                })
                .collect();
            ordered.clear();
            while !pool.is_empty() {
                let total: i64 = pool.iter().map(|(_, weight)| weight).sum();
                let picked = weighted_position(&pool, rng.random_range(0..total));
                let (index, _) = pool.remove(picked);
                ordered.push(candidates[index].clone());
            }
        }
        Strategy::RoundRobin => {
            let start = stats.next_cursor(route_id, candidates.len());
            ordered.rotate_left(start);
        }
        Strategy::Random => {
            for index in (1..ordered.len()).rev() {
                ordered.swap(index, rng.random_range(0..=index));
            }
        }
        Strategy::P2c => {
            let first = rng.random_range(0..ordered.len());
            let second = rng.random_range(0..ordered.len() - 1);
            let second = if second >= first { second + 1 } else { second };
            let lighter =
                if stats.inflight(candidates[first].0) <= stats.inflight(candidates[second].0) {
                    first
                } else {
                    second
                };
            ordered.swap(0, lighter);
        }
        Strategy::LeastUsed => {
            ordered.sort_by_key(|(provider_id, _)| stats.inflight(*provider_id));
        }
        Strategy::CostOptimized => {
            ordered.sort_by_key(|candidate| match context.prices.get(candidate) {
                Some(&(input, output)) => (false, i128::from(input) + i128::from(output)),
                None => (true, 0),
            });
        }
        Strategy::Latency => {
            ordered.sort_by(|a, b| {
                stats
                    .ewma(a.0, &a.1)
                    .unwrap_or(0.0)
                    .total_cmp(&stats.ewma(b.0, &b.1).unwrap_or(0.0))
            });
        }
        Strategy::ContextFit => {
            // 0 = known to fit (smallest window wins), 1 = unknown, 2 = too small.
            // Snapshot contexts are keyed by bare model id (metadata sync);
            // candidates may carry router prefixes or variant suffixes.
            let bucket = |model: &str| match context.contexts.get(&crate::metadata::bare_id(model))
            {
                Some(window) if *window >= context.estimated_tokens => (0, *window),
                Some(_) => (2, 0),
                None => (1, 0),
            };
            ordered.sort_by_key(|(_, model)| bucket(model));
        }
        Strategy::Sticky => {
            if let Some(last) = stats.last_good(route_id)
                && let Some(position) = ordered.iter().position(|candidate| *candidate == last)
            {
                ordered.swap(0, position);
            }
        }
        Strategy::ConversationSticky => {
            if let Some(last) = context
                .conversation
                .and_then(|key| stats.conversation_good(key))
                && let Some(position) = ordered.iter().position(|candidate| *candidate == last)
            {
                // Rotate, so the candidates before it keep their saved order.
                ordered[..=position].rotate_right(1);
            }
        }
    }
    ordered
}

/// Rough input estimate for routing and quota reservation, at four UTF-8
/// bytes per token. Actual usage still comes from upstream responses.
pub fn estimate_tokens(system: Option<&str>, messages: &[crate::protocol::Message]) -> i64 {
    let mut bytes = system.map_or(0, str::len);
    for message in messages {
        // Message.text already joins ordinary text blocks. Tool results
        // are separate and can share a message with ordinary text.
        bytes += message.text.len();
        for block in &message.content {
            if let crate::protocol::ContentBlock::ToolResult { content, .. } = block {
                bytes += content
                    .iter()
                    .filter_map(crate::protocol::ContentBlock::as_text)
                    .map(str::len)
                    .sum::<usize>();
            }
        }
    }
    (bytes.div_ceil(4) as i64).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn candidates() -> Vec<(i64, String)> {
        vec![
            (1, "a".into()),
            (2, "b".into()),
            (3, "c".into()),
            (4, "d".into()),
        ]
    }

    fn context() -> OrderContext<'static> {
        static PRICES: std::sync::LazyLock<HashMap<(i64, String), (i64, i64)>> =
            std::sync::LazyLock::new(HashMap::new);
        static CONTEXTS: std::sync::LazyLock<HashMap<String, i64>> =
            std::sync::LazyLock::new(HashMap::new);
        OrderContext {
            route_id: 7,
            conversation: None,
            prices: &PRICES,
            contexts: &CONTEXTS,
            estimated_tokens: 100,
        }
    }

    fn run(
        strategy: Strategy,
        stats: &RoutingStats,
        context: &OrderContext<'_>,
        seed: u64,
    ) -> Vec<(i64, String)> {
        order_with(
            strategy,
            7,
            &candidates(),
            &[1, 1, 1, 1],
            stats,
            context,
            &mut StdRng::seed_from_u64(seed),
        )
    }

    #[test]
    fn parse_accepts_all_ids_and_rejects_unknown() {
        for id in STRATEGY_IDS {
            assert!(Strategy::parse(id).is_some(), "{id}");
        }
        assert!(Strategy::parse("failover").is_none());
        assert!(Strategy::parse("").is_none());
    }

    #[test]
    fn priority_and_unknown_keep_saved_order() {
        let stats = RoutingStats::default();
        assert_eq!(run(Strategy::Priority, &stats, &context(), 1), candidates());
        assert_eq!(
            order("nonsense", 7, &candidates(), &[], &stats, &context()),
            candidates()
        );
    }

    #[test]
    fn round_robin_cycles_through_all_candidates() {
        let stats = RoutingStats::default();
        for expected_start in 0..4 {
            let ordered = run(Strategy::RoundRobin, &stats, &context(), 0);
            assert_eq!(ordered[0], candidates()[expected_start]);
            assert_eq!(ordered.len(), 4);
        }
        // Fifth request wraps to the first candidate again.
        assert_eq!(
            run(Strategy::RoundRobin, &stats, &context(), 0)[0],
            candidates()[0]
        );
    }

    #[test]
    fn random_and_weighted_are_permutations() {
        let stats = RoutingStats::default();
        for strategy in [Strategy::Random, Strategy::Weighted, Strategy::P2c] {
            for seed in 0..8 {
                let mut ordered = run(strategy, &stats, &context(), seed);
                ordered.sort();
                assert_eq!(ordered, candidates());
            }
        }
    }

    #[test]
    fn weighted_duplicate_candidates_preserve_first_choice_distribution() {
        let saved = [(1, "a".into()), (1, "a".into()), (2, "b".into())];
        let weights = candidate_weights(&saved, &[1, 100, 100], &saved);
        let pool: Vec<_> = weights.iter().copied().enumerate().collect();
        // Enumerate the exact first draw, including both slots for A.
        let mut picks = [0; 3];
        for draw in 0..weights.iter().sum::<i64>() {
            picks[weighted_position(&pool, draw)] += 1;
        }
        assert_eq!((picks[0] + picks[1], picks[2]), (101, 100));
        assert_eq!(picks, [1, 100, 100]);
        assert_eq!(weights.as_ref(), [1, 100, 100]);
    }

    #[test]
    fn weighted_duplicate_candidates_follow_reordered_survivors() {
        let a = (1, "a".to_owned());
        let b = (1, "b".to_owned());
        let saved = [a.clone(), b.clone(), (2, "a".into()), a.clone()];
        // The plugin drops provider 2, moves B first and adds a third A.
        let survivors = [b, a.clone(), a.clone(), a];
        let weights = candidate_weights(&saved, &[2, 30, 6, 75], &survivors);
        assert_eq!(weights.as_ref(), [30, 2, 75, 1]);
    }

    #[test]
    fn weighted_respects_weight_skew() {
        let stats = RoutingStats::default();
        let mut first_counts = [0usize; 4];
        for seed in 0..400 {
            let ordered = order_with(
                Strategy::Weighted,
                7,
                &candidates(),
                &[90, 5, 3, 2],
                &stats,
                &context(),
                &mut StdRng::seed_from_u64(seed),
            );
            let position = candidates().iter().position(|c| *c == ordered[0]).unwrap();
            first_counts[position] += 1;
        }
        assert!(first_counts[0] > 300, "{first_counts:?}");
        assert!(first_counts[1] < 60, "{first_counts:?}");
    }

    #[test]
    fn least_used_and_p2c_prefer_idle_providers() {
        let stats = RoutingStats::default();
        stats.enter(1);
        stats.enter(1);
        stats.enter(3);
        let ordered = run(Strategy::LeastUsed, &stats, &context(), 0);
        assert_eq!(ordered[0].0, 2);
        assert_eq!(ordered.last().unwrap().0, 1);
        // With provider 1 loaded, p2c must never promote it over an idle pick.
        for seed in 0..16 {
            let ordered = run(Strategy::P2c, &stats, &context(), seed);
            assert_ne!(ordered[0].0, 1);
        }
        stats.leave(1);
        stats.leave(1);
        assert_eq!(stats.inflight(1), 0);
    }

    #[test]
    fn cost_optimized_sorts_priced_first_then_unpriced() {
        let stats = RoutingStats::default();
        let mut prices = HashMap::new();
        prices.insert((3, "c".to_string()), (100, 200));
        prices.insert((1, "a".to_string()), (500, 500));
        let context = OrderContext {
            prices: &prices,
            ..context()
        };
        let ordered = run(Strategy::CostOptimized, &stats, &context, 0);
        assert_eq!(ordered[0].0, 3);
        assert_eq!(ordered[1].0, 1);
        // Unpriced candidates keep relative saved order behind priced ones.
        assert_eq!(ordered[2].0, 2);
        assert_eq!(ordered[3].0, 4);
    }

    #[test]
    fn cost_optimized_orders_extreme_prices_before_unpriced() {
        let stats = RoutingStats::default();
        // Candidate 1 is unpriced. The other totals are 2*MAX, MAX+1 and MAX.
        let prices = HashMap::from([
            ((2, "b".to_string()), (i64::MAX, i64::MAX)),
            ((3, "c".to_string()), (i64::MAX, 1)),
            ((4, "d".to_string()), (i64::MAX - 1, 1)),
        ]);
        let context = OrderContext {
            prices: &prices,
            ..context()
        };
        let ordered = run(Strategy::CostOptimized, &stats, &context, 0);
        let ids: Vec<_> = ordered.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [4, 3, 2, 1]);
    }

    #[test]
    fn latency_prefers_observed_fast_and_penalizes_failures() {
        let stats = RoutingStats::default();
        stats.record(7, 2, "b", true, 40);
        stats.record(7, 2, "b", false, 0);
        assert_eq!(stats.ewma(2, "b"), Some(1_528.0));
        stats.record(7, 3, "c", false, 0);
        let ordered = run(Strategy::Latency, &stats, &context(), 0);
        // Unknown candidates (no samples) rank ahead of measured ones.
        assert_eq!(ordered[0].0, 1);
        assert_eq!(ordered[2].0, 2);
        assert_eq!(ordered[3].0, 3);
        // Sticky remembers only the successful candidate.
        let sticky = run(Strategy::Sticky, &stats, &context(), 0);
        assert_eq!(sticky[0], (2, "b".to_string()));
    }

    #[test]
    fn latency_failure_cannot_lower_ewma_but_success_can() {
        let stats = RoutingStats::default();
        stats.record(7, 1, "a", true, 9_000);
        stats.record(7, 2, "b", true, 10_000);
        stats.record(7, 2, "b", false, 20_000);

        let after_failure = stats.ewma(2, "b").unwrap();
        assert!(after_failure >= 10_000.0, "B dropped to {after_failure} ms");
        let input = [(2, "b".into()), (1, "a".into())];
        assert_eq!(
            order("latency", 7, &input, &[], &stats, &context()),
            [(1, "a".into()), (2, "b".into())]
        );

        stats.record(7, 2, "b", true, 1_000);
        assert_eq!(stats.ewma(2, "b"), Some(7_300.0));
    }

    #[test]
    fn context_fit_prefers_smallest_fitting_window() {
        let stats = RoutingStats::default();
        let mut contexts_map = HashMap::new();
        contexts_map.insert("a".to_string(), 200_000);
        contexts_map.insert("b".to_string(), 8_000);
        contexts_map.insert("c".to_string(), 50);
        let context = OrderContext {
            contexts: &contexts_map,
            estimated_tokens: 100,
            ..context()
        };
        let ordered = run(Strategy::ContextFit, &stats, &context, 0);
        assert_eq!(ordered[0].1, "b"); // smallest fitting
        assert_eq!(ordered[1].1, "a"); // larger fitting
        assert_eq!(ordered[2].1, "d"); // unknown
        assert_eq!(ordered[3].1, "c"); // too small
    }

    #[test]
    fn conversation_sticky_keeps_saved_order_until_a_conversation_succeeds() {
        use crate::protocol::{ChatRequest, Message, Role};
        let stats = RoutingStats::default();
        let request = |first: &str| ChatRequest {
            messages: vec![
                Message::new(Role::System, "system"),
                Message::new(Role::User, first),
                Message::new(Role::Assistant, "earlier answer"),
                Message::new(Role::User, "follow-up"),
            ],
            ..Default::default()
        };
        let talk = Conversation::new(3, 7, &request("first question")).unwrap();
        let other_key = Conversation::new(4, 7, &request("first question")).unwrap();
        let other_talk = Conversation::new(3, 7, &request("another question")).unwrap();
        assert_ne!(talk, other_key);
        assert_ne!(talk, other_talk);
        // Only the first user message identifies the conversation: later
        // turns and the same key's other conversation do not.
        assert_eq!(
            talk,
            Conversation::new(3, 7, &request("first question")).unwrap()
        );
        assert!(Conversation::new(3, 7, &request("")).is_none());
        assert!(Conversation::new(3, 7, &ChatRequest::default()).is_none());

        // Without a memory, or for another conversation, the saved order stands.
        let scoped = OrderContext {
            conversation: Some(talk),
            ..context()
        };
        assert_eq!(
            order_with(
                Strategy::ConversationSticky,
                7,
                &candidates(),
                &[1; 4],
                &stats,
                &scoped,
                &mut StdRng::seed_from_u64(0)
            ),
            candidates()
        );

        // A failure cannot establish a preference. A success does so only
        // within its own key and conversation.
        stats.record_conversation(Some(talk), 1, "a", false);
        assert_eq!(
            order_with(
                Strategy::ConversationSticky,
                7,
                &candidates(),
                &[1; 4],
                &stats,
                &scoped,
                &mut StdRng::seed_from_u64(0)
            ),
            candidates()
        );
        stats.record_conversation(Some(talk), 3, "c", true);
        for outside in [None, Some(other_key), Some(other_talk)] {
            let outside = OrderContext {
                conversation: outside,
                ..context()
            };
            assert_eq!(
                order_with(
                    Strategy::ConversationSticky,
                    7,
                    &candidates(),
                    &[1; 4],
                    &stats,
                    &outside,
                    &mut StdRng::seed_from_u64(0)
                ),
                candidates()
            );
        }
        let ordered = order_with(
            Strategy::ConversationSticky,
            7,
            &candidates(),
            &[1; 4],
            &stats,
            &scoped,
            &mut StdRng::seed_from_u64(0),
        );
        assert_eq!(ordered[0], (3, "c".to_string()));
        // Every other candidate keeps its saved order behind the sticky one.
        assert_eq!(ordered[1..3], candidates()[0..2]);
        assert_eq!(ordered[3], candidates()[3]);
        // A later success on another candidate moves the conversation again.
        stats.record_conversation(Some(talk), 2, "b", true);
        let ordered = order_with(
            Strategy::ConversationSticky,
            7,
            &candidates(),
            &[1; 4],
            &stats,
            &scoped,
            &mut StdRng::seed_from_u64(0),
        );
        assert_eq!(ordered[0], (2, "b".to_string()));
    }

    #[test]
    fn conversation_sticky_only_forgets_the_matching_failed_candidate() {
        let stats = RoutingStats::default();
        let talk = Conversation {
            client_key_id: 1,
            route_id: 7,
            first_message: 1,
        };
        let other = Conversation {
            first_message: 2,
            ..talk
        };
        let scoped = OrderContext {
            conversation: Some(talk),
            ..context()
        };
        let ordered = || run(Strategy::ConversationSticky, &stats, &scoped, 0);

        stats.record_conversation(Some(talk), 1, "a", true);
        assert_eq!(ordered(), candidates());
        stats.record_conversation(Some(talk), 2, "b", true);
        assert_eq!(ordered()[0], (2, "b".into()));

        // A late failure from the previous candidate must not evict B,
        // even when the failed candidate shares B's provider or model.
        for (provider, model) in [(1, "a"), (2, "a"), (1, "b")] {
            stats.record_conversation(Some(talk), provider, model, false);
            assert_eq!(ordered()[0], (2, "b".into()));
        }

        stats.record_conversation(Some(other), 2, "b", true);
        stats.record_conversation(Some(talk), 2, "b", false);
        assert_eq!(ordered(), candidates());
        assert_eq!(stats.conversation_good(other), Some((2, "b".into())));
    }

    #[test]
    fn expired_conversation_does_not_get_one_last_sticky_request() {
        let stats = RoutingStats::default();
        let talk = Conversation {
            client_key_id: 1,
            route_id: 7,
            first_message: 1,
        };
        stats.record_conversation(Some(talk), 2, "b", true);
        assert_eq!(stats.conversation_good(talk), Some((2, "b".into())));
        stats
            .inner
            .lock()
            .unwrap()
            .conversations
            .get_mut(&talk)
            .unwrap()
            .1 -= CONVERSATION_TTL;
        assert_eq!(stats.conversation_good(talk), None);
    }

    #[test]
    fn conversation_memory_is_bounded() {
        let stats = RoutingStats::default();
        let talk = |index: u64| Conversation {
            client_key_id: 1,
            route_id: 7,
            first_message: index,
        };
        for index in 0..MAX_CONVERSATIONS as u64 {
            stats.record_conversation(Some(talk(index)), 1, "a", true);
        }
        assert_eq!(
            stats.inner.lock().unwrap().conversations.len(),
            MAX_CONVERSATIONS
        );
        stats.record_conversation(Some(talk(2)), 2, "b", true);
        assert_eq!(stats.conversation_good(talk(0)), Some((1, "a".into())));
        stats
            .inner
            .lock()
            .unwrap()
            .conversations
            .get_mut(&talk(0))
            .unwrap()
            .1 -= CONVERSATION_TTL;
        stats.record_conversation(Some(talk(u64::MAX)), 1, "a", true);
        let inner = stats.inner.lock().unwrap();
        assert_eq!(inner.conversations.len(), MAX_CONVERSATIONS);
        assert!(inner.conversations.contains_key(&talk(u64::MAX)));
        assert!(!inner.conversations.contains_key(&talk(0)));
    }

    #[test]
    fn single_candidate_is_untouched() {
        let stats = RoutingStats::default();
        for id in STRATEGY_IDS {
            let one = vec![(9, "solo".to_string())];
            assert_eq!(order(id, 7, &one, &[5], &stats, &context()), one);
        }
    }

    #[test]
    fn context_fit_tool_result_size_changes_the_selected_window() {
        use crate::protocol::{Protocol, decode_request, encode_request};
        use serde_json::json;

        let contexts = HashMap::from([("small".into(), 8_192), ("large".into(), 32_768)]);
        let candidates = [(1, "small".into()), (2, "large".into())];
        let large = "red ".repeat(16_384);
        let (head, tail) = large.split_at(large.len() / 2);
        for (content, expected_body, estimate, first) in [
            (json!(""), "", 1, "small"),
            (json!(large), large.as_str(), 16_385, "large"),
            (
                json!([{"type":"text","text":head}, {"type":"text","text":tail}]),
                large.as_str(),
                16_385,
                "large",
            ),
        ] {
            let request = decode_request(
                Protocol::OpenAI,
                json!({"model":"route","messages":[
                    {"role":"user","content":"abcd"},
                    {"role":"assistant","content":null,"tool_calls":[
                        {"id":"call","type":"function","function":{"name":"search","arguments":"{}"}}
                    ]},
                    {"role":"tool","tool_call_id":"call","content":content}
                ]}),
                None,
            )
            .unwrap();
            let estimated_tokens = estimate_tokens(request.system.as_deref(), &request.messages);
            let ordered = order(
                "context-fit",
                7,
                &candidates,
                &[],
                &RoutingStats::default(),
                &OrderContext {
                    contexts: &contexts,
                    estimated_tokens,
                    ..context()
                },
            );
            let selected = ordered[0].1.as_str();
            let encoded = encode_request(Protocol::OpenAI, &request, selected).unwrap();
            assert_eq!(encoded["messages"][2]["content"], expected_body);
            assert_eq!((estimated_tokens, selected), (estimate, first));
        }
    }

    #[test]
    fn context_fit_tool_results_and_ordinary_text_are_each_counted_once() {
        use crate::protocol::{Protocol, decode_request};
        use serde_json::json;

        let request = decode_request(
            Protocol::Anthropic,
            json!({"model":"route","max_tokens":100,"system":"sys!","messages":[
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"a","content":"data"},
                    {"type":"tool_result","tool_use_id":"b","content":[
                        {"type":"text","text":"more"}, {"type":"text","text":"here"}
                    ]},
                    {"type":"text","text":"note"}
                ]}
            ]}),
            None,
        )
        .unwrap();
        assert_eq!(
            estimate_tokens(request.system.as_deref(), &request.messages),
            5
        );
    }

    #[test]
    fn estimate_tokens_counts_system_and_messages() {
        use crate::protocol::Message;
        let message = Message {
            role: crate::protocol::Role::User,
            text: "0123456789ab".into(),
            content: vec![],
            responses_reasoning: None,
            anthropic_cache_control: Default::default(),
        };
        assert_eq!(estimate_tokens(Some("abcd"), &[message]), 4);
        assert_eq!(estimate_tokens(None, &[]), 1);
    }

    #[test]
    fn inflight_slot_releases_on_drop_and_early_return() {
        let stats = RoutingStats::shared();
        {
            let _slot = stats.inflight_slot(5);
            assert_eq!(stats.inflight(5), 1);
            let _second = stats.inflight_slot(5);
            assert_eq!(stats.inflight(5), 2);
        }
        assert_eq!(stats.inflight(5), 0);
        fn early_return(stats: &Arc<RoutingStats>) -> Result<(), ()> {
            let _slot = stats.inflight_slot(6);
            Err(())
        }
        assert!(early_return(&stats).is_err());
        assert_eq!(stats.inflight(6), 0);
    }

    #[test]
    fn context_fit_matches_prefixed_candidates_by_bare_id() {
        let stats = RoutingStats::default();
        let mut contexts_map = HashMap::new();
        contexts_map.insert("a".to_string(), 200_000);
        contexts_map.insert("b".to_string(), 8_000);
        contexts_map.insert("c".to_string(), 50);
        let context = OrderContext {
            contexts: &contexts_map,
            estimated_tokens: 100,
            ..context()
        };
        let prefixed = vec![
            (1, "vendor/a".to_string()),
            (2, "router-b".to_string()),
            (3, "c".to_string()),
            (4, "d".to_string()),
        ];
        let ordered = order_with(
            Strategy::ContextFit,
            7,
            &prefixed,
            &[1, 1, 1, 1],
            &stats,
            &context,
            &mut StdRng::seed_from_u64(0),
        );
        // vendor/a resolves to the known large window; router-b stays unknown
        // (bare_id only strips vendor prefixes, not router prefixes).
        assert_eq!(ordered[0].1, "vendor/a");
        assert_eq!(ordered[1].1, "router-b");
        assert_eq!(ordered[2].1, "d");
        assert_eq!(ordered[3].1, "c");
    }
}

//! API prices and the prompt cache. Prices are USD per million tokens from the public price
//! pages of 2026-11-20 (Anthropic, DeepSeek, OpenAI, Google). A subscription pays differently;
//! the window labels these numbers as API prices.
//!
//! Some prices depend on the call, not only the model: Haiku 5.5 costs more for prompts over
//! 100K tokens, DeepSeek costs twice as much in its peak hours. [`bucket`] names the price a
//! call falls under, and the transcript sums tokens per bucket.

use crate::Usage;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_write_long: f64,
    pub cache_read: f64,
}

impl Price {
    const fn new(input: f64, output: f64, cache_write: f64, cache_write_long: f64, cache_read: f64) -> Self {
        Self { input, output, cache_write, cache_write_long, cache_read }
    }

    fn scaled(self, factor: f64) -> Self {
        Self::new(
            self.input * factor,
            self.output * factor,
            self.cache_write * factor,
            self.cache_write_long * factor,
            self.cache_read * factor,
        )
    }

    /// The cost of these tokens in USD.
    pub fn cost(&self, usage: &Usage) -> f64 {
        // `cache_write_long` is a part of `cache_write`: clamp it so a reader that gives
        // more long writes than writes bills no token twice and none that was not written.
        let long_writes = usage.cache_write_long.min(usage.cache_write);
        let short_writes = usage.cache_write - long_writes;
        (usage.input as f64 * self.input
            + usage.output as f64 * self.output
            + usage.cache_read as f64 * self.cache_read
            + short_writes as f64 * self.cache_write
            + long_writes as f64 * self.cache_write_long)
            / 1e6
    }
}

/// How long a provider keeps a prompt in its cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheKind {
    /// Anthropic: 5 minutes or 1 hour after the last use, as the call asked.
    Explicit,
    /// DeepSeek: on by default, cleared "within a few hours to a few days".
    Automatic,
    /// OpenAI: automatic, kept while the prefix is in use.
    AutomaticShort,
}

const LONG_PROMPT: &str = "@long";
const PEAK: &str = "@peak";
const FAST: &str = "@fast";

/// Whether a model or bucket name refers to fast-mode inference (e.g. `claude-opus-5-6-fast`
/// or `claude-opus-5-6@fast`).
pub fn is_fast_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.ends_with(FAST)
        || lower
            .split(['@', '['])
            .next()
            .is_some_and(|name| name.split('-').any(|part| part == "fast"))
}

/// The version of a Claude model from its name, as (major, minor): `claude-opus-5-5` is
/// (5, 5), `claude-sonnet-4-5-20250929` (4, 5), `claude-sonnet-4-20250514` (4, 0), the
/// older `claude-3-5-sonnet` (3, 5). A date is not a version; a bucket's mark and a `[1m]`
/// are left out.
pub fn claude_version(model: &str) -> Option<(u32, u32)> {
    let model = model.to_ascii_lowercase();
    if !model.starts_with("claude") {
        return None;
    }
    let name = model.split(['@', '[']).next().unwrap_or_default();
    let number = |part: &str| (!part.is_empty() && part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit())).then(|| part.parse::<u32>().ok()).flatten();
    let parts: Vec<&str> = name.split('-').collect();
    let at = parts.iter().position(|part| number(part).is_some())?;
    let major = number(parts[at])?;
    let minor = parts.get(at + 1).and_then(|part| number(part)).unwrap_or(0);
    Some((major, minor))
}
fn family(model: &str) -> Option<(Price, CacheKind)> {
    let m = model.to_ascii_lowercase();
    let m = m.as_str();
    let claude = |price| Some((price, CacheKind::Explicit));
    // The models before 5 had prices of their own.
    if let Some((major, minor)) = claude_version(m).filter(|(major, _)| *major < 5) {
        let price = if m.contains("opus") {
            if (major, minor) >= (4, 5) { Price::new(5.0, 25.0, 6.25, 10.0, 0.50) } else { Price::new(15.0, 75.0, 18.75, 30.0, 1.50) }
        } else if m.contains("sonnet") {
            Price::new(3.0, 15.0, 3.75, 6.0, 0.30)
        } else if m.contains("haiku") {
            match (major, minor) {
                (4, _) => Price::new(1.0, 5.0, 1.25, 2.0, 0.10),
                (3, 5) => Price::new(0.80, 4.0, 1.0, 1.6, 0.08),
                _ => Price::new(0.25, 1.25, 0.30, 0.50, 0.03),
            }
        } else {
            return None;
        };
        return claude(price);
    }
    let fast = if is_fast_model(m) { 2.0 } else { 1.0 };
    if m.contains("fable") {
        return claude(Price::new(8.0, 40.0, 10.0, 16.0, 0.20).scaled(fast));
    }
    if m.contains("opus") {
        return claude(Price::new(4.0, 20.0, 5.0, 8.0, 0.20).scaled(fast));
    }
    if m.contains("sonnet") {
        return claude(Price::new(2.0, 10.0, 2.5, 4.0, 0.10).scaled(fast));
    }
    if m.contains("haiku") {
        let base = if m.contains(LONG_PROMPT) {
            Price::new(0.50, 2.50, 0.625, 1.0, 0.05)
        } else {
            Price::new(0.10, 0.50, 0.125, 0.20, 0.01)
        };
        return claude(base.scaled(fast));
    }
    if m.contains("deepseek") {
        let peak = if m.ends_with(PEAK) { 2.0 } else { 1.0 };
        let base = if m.contains("pro") {
            Price::new(0.66, 1.98, 0.66, 0.66, 0.022)
        } else {
            // deepseek-flash, also served as deepseek-v4.1-flash and deepseek-v4-flash.
            Price::new(0.15, 0.60, 0.15, 0.15, 0.003)
        };
        return Some((base.scaled(peak), CacheKind::Automatic));
    }
    if m.contains("gemini") || m.contains("orchestrator") {
        // Gemini, as Antigravity names it: the API's ids (`gemini-4-neon-high`) and the
        // names the app shows (`Gemini Neon (High)`, `Gemini Helium (High)`,
        // `Orchestrator (Carbon)`). Its cache is implicit and short: a prefix stays warm
        // for minutes, and a read costs a fraction of the input.
        let price = if m.contains("lite") || m.contains("hydrogen") {
            Price::new(0.10, 0.40, 0.10, 0.10, 0.01)
        } else if m.contains("flash") || m.contains("argon") {
            Price::new(0.30, 2.50, 0.30, 0.30, 0.03)
        } else if m.contains("helium") {
            Price::new(1.50, 7.50, 1.50, 1.50, 0.075)
        } else if m.contains("neon") {
            Price::new(1.25, 10.0, 1.25, 1.25, 0.125)
        } else if m.contains("carbon") || m.contains("pro") || m.contains("ultra") {
            Price::new(2.0, 12.0, 2.0, 2.0, 0.20)
        } else {
            Price::new(1.25, 10.0, 1.25, 1.25, 0.125)
        };
        return Some((price, CacheKind::AutomaticShort));
    }
    let openai = |price| Some((price, CacheKind::AutomaticShort));
    let table: [(&str, Price); 13] = [
        ("gpt-6.3-astra", Price::new(8.0, 40.0, 10.0, 20.0, 0.40)),
        ("gpt-6.2-astra", Price::new(8.0, 40.0, 10.0, 20.0, 0.40)),
        ("gpt-6.2-sol", Price::new(2.0, 10.0, 2.5, 5.0, 0.10)),
        ("gpt-6.1-sol", Price::new(2.0, 10.0, 2.5, 5.0, 0.10)),
        ("gpt-6.1-terra", Price::new(1.0, 5.0, 1.25, 2.5, 0.05)),
        ("gpt-6-astra", Price::new(10.0, 50.0, 12.5, 25.0, 1.0)),
        ("gpt-6-sol", Price::new(2.0, 10.0, 2.5, 5.0, 0.20)),
        ("gpt-6-luna", Price::new(0.10, 0.50, 0.125, 0.25, 0.01)),
        ("gpt-5.6-sol", Price::new(2.0, 10.0, 2.5, 5.0, 0.20)),
        ("gpt-5.6-terra", Price::new(1.0, 5.0, 1.25, 2.5, 0.05)),
        ("gpt-5.6-luna", Price::new(0.10, 0.50, 0.125, 0.25, 0.01)),
        ("gpt-5.5", Price::new(5.0, 30.0, 5.0, 5.0, 0.50)),
        ("gpt-5.3-codex", Price::new(1.75, 14.0, 1.75, 1.75, 0.175)),
    ];
    table.iter().find(|(name, _)| m.contains(name)).and_then(|(_, price)| openai(*price))
}

/// The price of a model, or of a bucket [`bucket`] made.
pub fn price_of(model: &str) -> Option<Price> {
    family(model).map(|(price, _)| price)
}

pub fn cache_kind(model: &str) -> Option<CacheKind> {
    family(model).map(|(_, kind)| kind)
}

/// DeepSeek's peak hours: 01:00–04:00 and 06:00–10:00 UTC, Monday to Friday.
fn deepseek_peak(timestamp_ms: i64) -> bool {
    let seconds = timestamp_ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let hour = seconds.rem_euclid(86_400) / 3_600;
    // 1970-01-01 was a Thursday: 0 = Thursday, so Saturday = 2, Sunday = 3.
    let weekday = days.rem_euclid(7);
    let weekend = weekday == 2 || weekday == 3;
    !weekend && ((1..4).contains(&hour) || (6..10).contains(&hour))
}

/// Whether a call of `model` with `context` tokens sees a prompt long enough for its own
/// price.
fn long_prompt(model: &str, context: u64) -> bool {
    let lower = model.to_ascii_lowercase();
    // Only Haiku 5 costs more for long prompts.
    lower.contains("haiku") && claude_version(&lower).is_none_or(|(major, _)| major >= 5) && context > 100_000
}

/// The name a call's tokens are summed under: the model, with a mark when the call falls
/// under a different price of the same model.
pub fn bucket(model: &str, usage: &Usage, timestamp_ms: i64) -> String {
    if long_prompt(model, usage.context()) {
        return format!("{model}{LONG_PROMPT}");
    }
    if model.to_ascii_lowercase().contains("deepseek") && deepseek_peak(timestamp_ms) {
        return format!("{model}{PEAK}");
    }
    model.to_owned()
}

/// The model name of a bucket.
pub fn bucket_model(mut bucket: &str) -> &str {
    loop {
        if let Some(rest) = bucket
            .strip_suffix(LONG_PROMPT)
            .or_else(|| bucket.strip_suffix(PEAK))
            .or_else(|| bucket.strip_suffix(FAST))
        {
            bucket = rest;
        } else {
            return bucket;
        }
    }
}

/// The cost of a session from its tokens per bucket, and whether every bucket had a price.
pub fn session_cost(usage_by_model: &[(String, Usage)]) -> (f64, bool) {
    let mut total = 0.0;
    let mut complete = true;
    for (bucket, usage) in usage_by_model {
        match price_of(bucket) {
            Some(price) => total += price.cost(usage),
            None if usage.context() + usage.output == 0 => {}
            None => complete = false,
        }
    }
    (total, complete)
}

/// The state of the prompt cache after the last call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheState {
    /// Kept for this many more milliseconds.
    Warm { left_ms: i64, ttl_ms: i64 },
    /// Gone this many milliseconds ago.
    Cold { since_ms: i64 },
    /// The provider keeps it for an unpublished time; the last call was this long ago.
    Automatic { idle_ms: i64 },
}

/// What the cache holds now. Anthropic's lifetime is the one the last write asked for: an
/// hour when any write of the session was long, five minutes otherwise.
pub fn cache_state(model: &str, total: &Usage, last_call_ms: i64, now_ms: i64) -> Option<CacheState> {
    let idle = (now_ms - last_call_ms).max(0);
    match cache_kind(model)? {
        CacheKind::Explicit => {
            let ttl_ms = if total.cache_write_long > 0 { 3_600_000 } else { 300_000 };
            Some(if idle < ttl_ms {
                CacheState::Warm { left_ms: ttl_ms - idle, ttl_ms }
            } else {
                CacheState::Cold { since_ms: idle - ttl_ms }
            })
        }
        CacheKind::Automatic | CacheKind::AutomaticShort => Some(CacheState::Automatic { idle_ms: idle }),
    }
}

/// The price of a model for a context of `context` tokens: the long-prompt bucket once a
/// Haiku 5 call is that long, so an estimate costs what its call would.
fn price_for(model: &str, context: u64) -> Option<Price> {
    if long_prompt(model, context) {
        return price_of(&format!("{model}{LONG_PROMPT}"));
    }
    price_of(model)
}

/// What it costs to send the current context once more: the floor of the next turn, and
/// the input of a compaction. `warm` reads it from the cache, cold writes it again.
pub fn context_cost(model: &str, context: u64, warm: bool, long_cache: bool) -> Option<f64> {
    let price = price_for(model, context)?;
    let per_token = if warm {
        price.cache_read
    } else if long_cache {
        price.cache_write_long
    } else {
        price.cache_write
    };
    Some(context as f64 * per_token / 1e6)
}

/// The context after a compaction besides its summary: the system prompt, the tools and
/// the memory files Claude Code sends with every call, about this many tokens.
pub const AFTER_COMPACT_BASE: u64 = 20_000;

/// What the next turn costs once the cache is gone, against compacting now while it holds
/// and then sending the smaller context cold.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactBet {
    /// The next turn's context written to the cache again, as it is.
    pub cold_turn: f64,
    /// The compaction now, reading the context from the cache.
    pub compact_now: f64,
    /// The next turn after it: the summary and the base written again.
    pub after: f64,
    /// A call that only reads the context from the cache, which keeps it for another life:
    /// what the next turn pays for its context while the cache holds.
    pub ping: f64,
}

impl CompactBet {
    /// What compacting now saves when the user comes back after the cache is gone.
    pub fn saving(&self) -> f64 {
        self.cold_turn - self.compact_now - self.after
    }

    /// What the user's absence costs if nothing is done: the next turn cold, not warm.
    pub fn let_go(&self) -> f64 {
        self.cold_turn - self.ping
    }

    /// The same for a compaction now: it and the smaller cold turn after it, not a warm turn.
    pub fn compact_extra(&self) -> f64 {
        self.compact_now + self.after - self.ping
    }
}

/// The bet of a compaction before the cache goes, for a context of `context` tokens.
pub fn compact_bet(model: &str, context: u64, long_cache: bool) -> Option<CompactBet> {
    let summary = (context / 20).clamp(2_000, 20_000);
    Some(CompactBet {
        cold_turn: context_cost(model, context, false, long_cache)?,
        compact_now: compact_cost(model, context, true, long_cache)?,
        after: context_cost(model, AFTER_COMPACT_BASE + summary, false, long_cache)?,
        ping: context_cost(model, context, true, long_cache)?,
    })
}

/// A compaction reads the whole context and writes a summary; the summary is about a
/// twentieth of the context, between 2K and 20K tokens.
pub fn compact_cost(model: &str, context: u64, warm: bool, long_cache: bool) -> Option<f64> {
    let price = price_for(model, context)?;
    let summary = (context / 20).clamp(2_000, 20_000);
    Some(context_cost(model, context, warm, long_cache)? + summary as f64 * price.output / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A big context gains from a compaction before the cache goes, a small one loses.
    #[test]
    fn a_compaction_pays_for_a_big_context_only() {
        let big = compact_bet("claude-opus-5-5", 400_000, false).unwrap();
        assert!(big.saving() > 1.0, "{big:?}");
        let small = compact_bet("claude-opus-5-5", 30_000, false).unwrap();
        assert!(small.saving() < 0.0, "{small:?}");
        assert!(compact_bet("gpt-unknown", 400_000, false).is_none());
    }

    #[test]
    fn claude_versions_are_read_from_the_name() {
        assert_eq!(claude_version("claude-opus-5-5"), Some((5, 5)));
        assert_eq!(claude_version("claude-opus-5-6"), Some((5, 6)));
        assert_eq!(claude_version("claude-sonnet-5-6"), Some((5, 6)));
        assert_eq!(claude_version("claude-opus-5-6-fast"), Some((5, 6)));
        assert_eq!(claude_version("claude-opus-5-6@fast"), Some((5, 6)));
        assert_eq!(claude_version("claude-opus-5-5[1m]"), Some((5, 5)));
        assert_eq!(claude_version("claude-haiku-5-5@long"), Some((5, 5)));
        assert_eq!(claude_version("claude-sonnet-4-5-20250929"), Some((4, 5)));
        assert_eq!(claude_version("claude-sonnet-4-20250514"), Some((4, 0)));
        assert_eq!(claude_version("claude-3-5-sonnet-20241022"), Some((3, 5)));
        assert_eq!(claude_version("claude-fable-5-2"), Some((5, 2)));
        assert_eq!(claude_version("gpt-5.5"), None);
    }

    #[test]
    fn claude_5_6_and_fast_mode_are_priced_accurately() {
        let opus = Price::new(4.0, 20.0, 5.0, 8.0, 0.20);
        let opus_fast = Price::new(8.0, 40.0, 10.0, 16.0, 0.40);
        let sonnet = Price::new(2.0, 10.0, 2.5, 4.0, 0.10);
        assert_eq!(price_of("claude-opus-5-6"), Some(opus));
        assert_eq!(price_of("claude-sonnet-5-6"), Some(sonnet));
        assert_eq!(price_of("claude-opus-5-6-fast"), Some(opus_fast));
        assert_eq!(price_of("claude-opus-5-6@fast"), Some(opus_fast));
        assert_eq!(price_of("claude-opus-5-6-fast@fast"), Some(opus_fast), "never double-scaled");
        assert_eq!(price_of("claude-opus-5-6-fast[1m]"), Some(opus_fast));
        assert_eq!(bucket_model("claude-opus-5-6@fast"), "claude-opus-5-6");
        assert_eq!(bucket_model("claude-haiku-5-5@fast@long"), "claude-haiku-5-5");
        assert!(!is_fast_model("claude-opus-5-6"));
        assert!(!is_fast_model("claude-breakfast-5-6"), "only the fast segment or @fast suffix");
    }

    /// The models before 5 are priced as they were, not as the ones of their family now.
    #[test]
    fn older_claude_models_keep_their_prices() {
        assert_eq!(price_of("claude-opus-4-1-20250805").unwrap().input, 15.0);
        assert_eq!(price_of("claude-opus-4-5-20251101").unwrap().input, 5.0);
        assert_eq!(price_of("claude-sonnet-4-5").unwrap().output, 15.0);
        assert_eq!(price_of("claude-haiku-4-5").unwrap().input, 1.0);
        assert_eq!(price_of("claude-3-5-haiku-20241022").unwrap().input, 0.80);
        assert_eq!(price_of("claude-opus-5-5").unwrap().input, 4.0);
        let long = Usage { input: 150_000, ..Default::default() };
        assert_eq!(bucket("claude-haiku-4-5", &long, 0), "claude-haiku-4-5", "only Haiku 5 has a long-prompt price");
        assert_eq!(bucket("claude-haiku-5-5", &long, 0), "claude-haiku-5-5@long");
    }

    #[test]
    fn a_real_haiku_turn_costs_what_claude_code_reported() {
        // The usage and the cost of one `claude -p --model haiku` turn, measured.
        let usage = Usage { input: 2, output: 196, cache_read: 30_008, cache_write: 18_088, cache_write_long: 18_088 };
        let cost = price_of("claude-haiku-5-5").unwrap().cost(&usage);
        assert!((cost - 0.004_015_88).abs() < 1e-9, "{cost}");
    }

    /// The long-lived writes are a part of all writes: a reader that reports more of them
    /// than there were still bills every token once, at the hourly rate, and no other.
    #[test]
    fn a_long_write_beyond_the_whole_write_is_clamped() {
        let price = price_of("claude-sonnet-5-5").unwrap();
        let split = Usage { cache_write: 100, cache_write_long: 40, ..Default::default() };
        let cost = price.cost(&split);
        assert!((cost - (60. * price.cache_write + 40. * price.cache_write_long) / 1e6).abs() < 1e-12, "{cost}");
        let too_long = Usage { cache_write: 100, cache_write_long: 150, ..Default::default() };
        let cost = price.cost(&too_long);
        assert!((cost - 100. * price.cache_write_long / 1e6).abs() < 1e-12, "{cost}");
    }

    #[test]
    fn buckets_split_long_haiku_prompts_and_deepseek_peaks() {
        let long = Usage { cache_read: 150_000, ..Default::default() };
        assert_eq!(bucket("claude-haiku-5-5", &long, 0), "claude-haiku-5-5@long");
        assert_eq!(price_of("claude-haiku-5-5@long").unwrap().input, 0.50);
        // 2026-11-16 was a Monday; 07:00 UTC is peak, 12:00 is not.
        let monday_7 = 1_794_812_400_000;
        assert!(deepseek_peak(monday_7));
        assert!(!deepseek_peak(monday_7 + 5 * 3_600_000));
        assert!(!deepseek_peak(monday_7 - 2 * 86_400_000), "Saturday");
        assert_eq!(price_of("deepseek-v4.1-flash@peak").unwrap().output, 1.20);
    }

    #[test]
    fn the_cache_cools_after_its_lifetime() {
        let long = Usage { cache_write_long: 10, cache_write: 10, ..Default::default() };
        assert_eq!(
            cache_state("claude-opus-5-5", &long, 0, 600_000),
            Some(CacheState::Warm { left_ms: 3_000_000, ttl_ms: 3_600_000 })
        );
        assert_eq!(cache_state("claude-opus-5-5", &Usage::default(), 0, 600_000), Some(CacheState::Cold { since_ms: 300_000 }));
        assert!(matches!(cache_state("deepseek-v4.1-flash", &Usage::default(), 0, 5), Some(CacheState::Automatic { .. })));
        assert_eq!(cache_state("mystery", &Usage::default(), 0, 5), None);
    }

    /// The estimates of the cost panel use the long-prompt price once a Haiku 5 context
    /// passes 100K, as the bucket of the call itself does.
    #[test]
    fn estimates_of_a_long_haiku_prompt_use_its_own_price() {
        let short = context_cost("claude-haiku-5-5", 50_000, true, false).unwrap();
        let long = context_cost("claude-haiku-5-5", 150_000, true, false).unwrap();
        assert!((short - 0.000_5).abs() < 1e-12, "{short}");
        assert!((long - 0.007_5).abs() < 1e-12, "{long}");
        assert_eq!(context_cost("claude-haiku-5-5", 100_000, true, false), Some(0.001), "the mark is past 100K");
        // The summary is written at the output price of the same bucket.
        let compact = compact_cost("claude-haiku-5-5", 150_000, true, false).unwrap();
        assert!((compact - (0.007_5 + 0.018_75)).abs() < 1e-12, "{compact}");
    }

    #[test]
    fn compaction_reads_the_context_and_writes_a_summary() {
        let warm = compact_cost("claude-sonnet-5-5", 200_000, true, true).unwrap();
        // 200K cache reads at $0.10 plus a 10K summary at $10.
        assert!((warm - (0.02 + 0.10)).abs() < 1e-9, "{warm}");
        let cold = compact_cost("claude-sonnet-5-5", 200_000, false, true).unwrap();
        assert!(cold > warm);
    }

    /// Gemini's tiers, from the ids Antigravity runs and the names it shows, each priced
    /// with an implicit short-lived cache on.
    #[test]
    fn gemini_models_are_priced_by_their_tier() {
        assert_eq!(price_of("gemini-4-neon-medium").unwrap(), Price::new(1.25, 10.0, 1.25, 1.25, 0.125));
        assert_eq!(price_of("gemini-helium-high").unwrap(), Price::new(1.50, 7.50, 1.50, 1.50, 0.075));
        assert_eq!(price_of("Gemini Helium (High)").unwrap(), Price::new(1.50, 7.50, 1.50, 1.50, 0.075));
        assert_eq!(price_of("Orchestrator (Neon)").unwrap(), Price::new(1.25, 10.0, 1.25, 1.25, 0.125));
        assert_eq!(price_of("Orchestrator (Carbon)").unwrap(), Price::new(2.0, 12.0, 2.0, 2.0, 0.20));
        assert_eq!(price_of("gemini-pro-orchestrator").unwrap(), Price::new(2.0, 12.0, 2.0, 2.0, 0.20));
        assert_eq!(price_of("gemini-pro-orchestrator-neon").unwrap(), Price::new(1.25, 10.0, 1.25, 1.25, 0.125));
        assert_eq!(price_of("gemini-4-carbon").unwrap(), Price::new(2.0, 12.0, 2.0, 2.0, 0.20));
        assert_eq!(price_of("gemini-4-argon").unwrap(), Price::new(0.30, 2.50, 0.30, 0.30, 0.03));
        assert_eq!(price_of("gemini-4-hydrogen").unwrap(), Price::new(0.10, 0.40, 0.10, 0.10, 0.01));
        assert_eq!(price_of("gemini-2.5-pro").unwrap(), Price::new(2.0, 12.0, 2.0, 2.0, 0.20));
        assert_eq!(price_of("gemini-2.5-flash").unwrap(), Price::new(0.30, 2.50, 0.30, 0.30, 0.03));
        assert_eq!(price_of("gemini-2.5-flash-lite").unwrap(), Price::new(0.10, 0.40, 0.10, 0.10, 0.01));
        // The label Antigravity keeps as the session's model prices as its API id does.
        assert_eq!(price_of("Gemini 4 Neon (High)"), price_of("gemini-4-neon-high"));
        // An unfamiliar Gemini model falls back to the Pro rate, not to no price.
        assert_eq!(price_of("gemini-9-unknown").unwrap(), Price::new(1.25, 10.0, 1.25, 1.25, 0.125));
    }

    /// Gemini's cache is implicit and short, so the prompt-cache row has a state to show.
    #[test]
    fn gemini_models_have_an_implicit_short_cache() {
        for model in ["gemini-4-neon-medium", "gemini-4-carbon", "gemini-4-argon", "gemini-4-hydrogen", "gemini-2.5-pro", "gemini-2.5-flash"] {
            assert_eq!(cache_kind(model), Some(CacheKind::AutomaticShort), "{model}");
        }
        assert_eq!(cache_kind("Gemini 4 Neon (High)"), Some(CacheKind::AutomaticShort));
        let expected = Some(CacheState::Automatic { idle_ms: 90_000 });
        assert_eq!(cache_state("gemini-4-neon-high", &Usage::default(), 0, 90_000), expected);
    }

    #[test]
    fn a_gemini_turn_is_costed_with_its_cached_reads() {
        // 200K read from the cache, 10K fresh input and 2K of output.
        let usage = Usage { input: 10_000, output: 2_000, cache_read: 200_000, ..Default::default() };
        let cost = price_of("gemini-4-neon-medium").unwrap().cost(&usage);
        assert!((cost - (0.0125 + 0.025 + 0.02)).abs() < 1e-9, "{cost}");
        let (total, complete) = session_cost(&[("gemini-4-neon-medium".to_owned(), usage)]);
        assert!(complete);
        assert!((total - cost).abs() < 1e-12, "{total}");
    }
}

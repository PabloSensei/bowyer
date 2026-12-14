//! The prompt cache of a Claude Code session kept while the user is away. Shortly before it
//! goes, the window pings the session: a call that reads the whole context from the cache,
//! which keeps it for another life, at about a tenth of the context's price, stopped as soon
//! as the model starts to answer and kept out of the session (`--no-session-persistence`).
//! It pings while the pings together cost less than giving up would (the rule of renting
//! skis: never more than twice what knowing the user's return would have cost); then it
//! compacts the session if that pays, or lets the cache go. Coming back to a cold cache
//! writes the whole context again; a compaction now (read from the cache) and the smaller
//! cold turn after it must save at least the threshold and at least what it costs, so it
//! pays even if the user comes back only every other time. A chain starts from a turn of
//! the window, or, for the open session with its switch on, from its history: a turn that
//! ran in a terminal or before the window was started again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use live::{LiveEvent, TurnSpec};
use model::pricing::{self, CacheState, CompactBet};
use model::{HarnessKind, SessionKey, Transcript, Usage};
use ui_kit::prelude::*;

use super::{Shell, now_ms, session_title};
use crate::i18n::t;

/// How long before the cache goes a ping or a compaction starts: Claude Code needs a few
/// seconds to start (its hooks and MCP servers), a host a few more for the connection, and a
/// call that arrives a moment late finds the cache gone and costs the most of all.
const LEAD_LOCAL_MS: i64 = 20_000;
const LEAD_HOST_MS: i64 = 40_000;

/// At most this many pings in a row, whatever the bet says.
const MAX_PINGS: u32 = 12;

/// What a ping says; the call is stopped before the answer, so the model never acts on it.
const PING_PROMPT: &str = "(Bowyer keeps the prompt cache of this session warm; this call is stopped before its answer.)";

/// The thresholds of the settings, in dollars at API prices; 0 turns it off.
pub(crate) const THRESHOLDS: [f64; 5] = [0.0, 0.10, 0.25, 0.50, 1.00];

/// What the window does next for a session the user is away from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Step {
    Ping,
    Compact,
}

/// The pings and the compaction after one turn of a session.
#[derive(Clone)]
pub(super) struct Chain {
    pub key: SessionKey,
    id: u64,
    /// The turn's spec: a ping or a compaction goes with the same model and options, so the
    /// call starts with the same prompt the cache holds.
    spec: TurnSpec,
    model: String,
    /// The context of the turn's last call, which the cache holds.
    context: u64,
    ttl_ms: i64,
    /// When the turn ended: a session written to later went on elsewhere.
    after_ms: i64,
    /// The session's `updated_ms` when the chain began (protects against host clock skew).
    baseline_updated_ms: i64,
    pub bet: CompactBet,
    pub pings: u32,
    /// What the pings cost so far, at API prices.
    pub spent: f64,
}

/// The next step planned for a session.
pub(super) struct Planned {
    pub chain: Chain,
    pub step: Step,
    /// When the last call went out: the cache lives from then.
    request_ms: i64,
    pub starts_ms: i64,
    expires_ms: i64,
}

/// What the window keeps for the caches of sessions.
#[derive(Default)]
pub(super) struct Keep {
    /// What being away must cost at least for the window to act, in dollars; 0 is off.
    pub min: f64,
    /// Compact once pings no longer pay; otherwise the cache goes.
    pub compact: bool,
    /// The switch of each session the user set, by its encoded key, over the settings.
    switches: HashMap<String, bool>,
    planned: Vec<Planned>,
    /// The chain of each session: a newer turn or a switch ends the old one.
    chains: HashMap<SessionKey, u64>,
    next_chain: u64,
    /// The last turn the window ran in each Claude session, to start a chain from.
    last_turns: HashMap<SessionKey, (TurnSpec, Transcript)>,
    /// Sessions whose running turn is a compaction the window started by itself.
    pub compacting: HashSet<SessionKey>,
    /// Sessions whose keep-warm ping call is currently in flight.
    pinging: HashSet<SessionKey>,
    /// When the last ping of each session went out, since its last turn: the cache lives
    /// from then.
    pinged: HashMap<SessionKey, i64>,
    /// Sessions whose chain ended because pings stopped paying and compacting was not to be.
    let_go: HashSet<SessionKey>,
    /// The last request of each session a chain was started for from its history, so the
    /// same history does not start one again after it ended.
    from_history: HashMap<SessionKey, i64>,
}

impl Keep {
    pub fn new(min: f64, compact: bool, switches: HashMap<String, bool>) -> Self {
        Self { min, compact, switches, ..Self::default() }
    }

    /// A start that failed: an automatic compaction that did not begin is not running, so
    /// what fails later in its session is the session's own, not the compaction's.
    pub(super) fn start_failed(&mut self, key: &SessionKey) {
        self.compacting.remove(key);
    }
}

/// Minimum cold-cache extra cost needed for a threshold: `None` is off, `Some(0.0)` means
/// the user turned it on explicitly for this session (keep warm whenever it saves > $0).
fn threshold_ok(saving: f64, min: Option<f64>) -> bool {
    match min {
        None => false,
        Some(m) if m <= 0.0 => saving > 0.0,
        Some(m) => saving >= m,
    }
}

/// Whether a compaction with `bet` is worth taking under `min`.
pub(crate) fn pays(bet: &CompactBet, min: Option<f64>) -> bool {
    threshold_ok(bet.saving(), min) && bet.saving() >= bet.compact_now
}

/// The next step after `pings` pings that cost `spent`: another ping while all of them stay
/// within what giving up costs; then the compaction, if allowed and it pays; else nothing.
pub(crate) fn next_step(bet: &CompactBet, min: Option<f64>, compact: bool, pings: u32, spent: f64) -> Option<Step> {
    if !threshold_ok(bet.let_go(), min) {
        return None;
    }
    let compacts = compact && pays(bet, min);
    let give_up = if compacts { bet.compact_extra().min(bet.let_go()) } else { bet.let_go() };
    if pings < MAX_PINGS && spent + bet.ping <= give_up {
        Some(Step::Ping)
    } else if compacts {
        Some(Step::Compact)
    } else {
        None
    }
}

/// Effective threshold for a session: an explicit per-session toggle (`Some(true)`) keeps it
/// warm without rejecting smaller contexts behind a dollar threshold; `Some(false)` turns it off;
/// `None` follows the global `min` setting.
fn session_threshold(switch: Option<bool>, min: f64) -> Option<f64> {
    match switch {
        Some(false) => None,
        Some(true) => Some(0.0),
        None => (min > 0.0).then_some(min),
    }
}

/// A prompt that compacts by itself: nothing to keep after it.
fn compacts(prompt: &str) -> bool {
    prompt.trim_start().starts_with("/compact")
}

/// Whether a ping read the context from the cache: a miss writes it all again.
fn hit(usage: &Usage, context: u64) -> bool {
    usage.cache_read * 10 >= context * 8
}

impl Shell {
    /// After a turn of the window ended well: a new chain from it, when the bet pays. A
    /// newer turn of the session ends the chain of the one before.
    pub(super) fn plan_auto_compact(&mut self, key: &SessionKey, spec: &TurnSpec, turn: Option<&Transcript>, cx: &mut Context<Self>) {
        self.end_chain(key);
        self.keep.pinged.remove(key);
        let Some(turn) = turn else { return };
        if key.harness != HarnessKind::Claude || key.id.is_empty() {
            return;
        }
        if compacts(&spec.prompt) {
            self.keep.last_turns.remove(key);
            return;
        }
        self.keep.last_turns.insert(key.clone(), (spec.clone(), turn.clone()));
        self.start_chain(key, cx);
    }

    fn end_chain(&mut self, key: &SessionKey) {
        self.keep.planned.retain(|planned| planned.chain.key != *key);
        self.keep.chains.remove(key);
        self.keep.let_go.remove(key);
    }

    /// A chain from the last turn of `key`, while its cache holds.
    fn start_chain(&mut self, key: &SessionKey, cx: &mut Context<Self>) {
        let Some((spec, turn)) = self.keep.last_turns.get(key).cloned() else { return };
        let Some(model) = turn
            .model
            .clone()
            .or_else(|| spec.model.clone())
            .or_else(|| self.open.as_ref().filter(|o| o.summary.key == *key).and_then(|o| o.model.clone()))
            .or_else(|| self.summaries.iter().find(|s| s.key == *key).and_then(|s| s.model.clone()))
        else {
            return;
        };
        let (Some(request_ms), Some(usage)) = (turn.last_request_ms, turn.last_usage) else { return };
        // A ping since the turn read the cache later.
        let request_ms = self.keep.pinged.get(key).map_or(request_ms, |pinged| request_ms.max(*pinged));
        let long_cache = turn.total_usage.cache_write_long > 0;
        let now = now_ms();
        let Some(CacheState::Warm { ttl_ms, .. }) = pricing::cache_state(&model, &turn.total_usage, request_ms, now) else { return };
        let Some(bet) = pricing::compact_bet(&model, usage.context(), long_cache) else { return };
        self.keep.next_chain += 1;
        let id = self.keep.next_chain;
        let baseline_updated_ms = self.summaries.iter().find(|s| s.key == *key).map_or(0, |s| s.updated_ms);
        self.keep.chains.insert(key.clone(), id);
        let chain = Chain {
            key: key.clone(),
            id,
            spec,
            model,
            context: usage.context(),
            ttl_ms,
            after_ms: now,
            baseline_updated_ms,
            bet,
            pings: 0,
            spent: 0.0,
        };
        self.plan_step(chain, request_ms, cx);
    }

    /// The next step of `chain`, whose last call went out at `request_ms`.
    fn plan_step(&mut self, chain: Chain, request_ms: i64, cx: &mut Context<Self>) {
        let Some(step) = next_step(&chain.bet, self.threshold_for(&chain.key), self.keep.compact, chain.pings, chain.spent) else {
            if chain.pings > 0 {
                self.keep.let_go.insert(chain.key.clone());
            }
            return;
        };
        let now = now_ms();
        let lead = if chain.spec.ssh.is_some() { LEAD_HOST_MS } else { LEAD_LOCAL_MS };
        let expires_ms = request_ms + chain.ttl_ms;
        // Too close to expiry for a call to land while still warm.
        if now >= expires_ms - 3_000 {
            return;
        }
        // If less than `lead` remains (for example right after clicking), fire immediately.
        let starts_ms = (expires_ms - lead).max(now);
        let (key, id, wait) = (chain.key.clone(), chain.id, (starts_ms - now) as u64);
        self.keep.planned.push(Planned { chain, step, request_ms, starts_ms, expires_ms });
        cx.spawn(async move |this, cx| {
            if wait > 0 {
                cx.background_executor().timer(std::time::Duration::from_millis(wait)).await;
            }
            this.update(cx, |this, cx| this.run_step(&key, id, request_ms, cx)).ok();
        })
        .detach();
    }

    /// The planned step of `key`, when nothing changed since it was planned: no turn runs
    /// there, and nothing else wrote the session. Someone typing there gets a ping rather
    /// than a compaction.
    fn run_step(&mut self, key: &SessionKey, id: u64, request_ms: i64, cx: &mut Context<Self>) {
        let Some(at) = self.keep.planned.iter().position(|planned| planned.chain.key == *key && planned.chain.id == id && planned.request_ms == request_ms) else { return };
        let planned = self.keep.planned.remove(at);
        let now = now_ms();
        if self.keep.chains.get(key) != Some(&id) || self.threshold_for(key).is_none() || self.quitting() || now >= planned.expires_ms - 3_000 {
            return;
        }
        if self.runs.iter().any(|run| run.key == *key && !run.finished) {
            return;
        }
        let summary = self.summaries.iter().find(|s| s.key == *key);
        let baseline = planned.chain.baseline_updated_ms.max(planned.chain.after_ms);
        if summary.is_some_and(|s| s.updated_ms > baseline + 15_000) {
            return;
        }
        let title = summary.map(session_title).unwrap_or_else(|| key.id.clone());
        let typing = self.open.as_ref().is_some_and(|open| open.summary.key == *key) && (!self.composer.text.trim().is_empty() || !self.attachments.is_empty());
        let step = match planned.step {
            Step::Compact if typing && planned.chain.pings < MAX_PINGS => Step::Ping,
            Step::Compact if typing => return,
            step => step,
        };
        match step {
            Step::Ping => self.ping(planned, cx),
            Step::Compact => {
                let mut compact = planned.chain.spec.clone();
                compact.prompt = "/compact".into();
                compact.session = Some(key.id.clone());
                compact.attachments = Vec::new();
                compact.drop_turn = None;
                compact.fork_at = None;
                self.keep.chains.remove(key);
                self.status = Some(t("autocompact.started").replace("{title}", &title).replace("{usd}", &super::cost_view::money(planned.chain.bet.saving())));
                self.keep.compacting.insert(key.clone());
                self.start_with_files(key.clone(), compact, Vec::new(), false, None, cx);
            }
        }
        cx.notify();
    }

    /// A ping of the session: it stops at the start of the answer, when the call has read
    /// the cache and shows how much of it; at the latest when the cache would go.
    fn ping(&mut self, planned: Planned, cx: &mut Context<Self>) {
        let chain = planned.chain;
        let mut spec = chain.spec.clone();
        spec.prompt = PING_PROMPT.into();
        spec.session = Some(chain.key.id.clone());
        spec.attachments = Vec::new();
        spec.drop_turn = None;
        spec.fork_at = None;
        spec.ping = true;
        let sent = now_ms();
        let turn = match live::start(spec) {
            Ok(turn) => turn,
            Err(error) => {
                self.keep.chains.remove(&chain.key);
                self.status = Some(format!("{}: {error}", t("error")));
                return;
            }
        };
        self.keep.pinging.insert(chain.key.clone());
        let (stop, mut events) = turn.into_parts();
        let done = Arc::new(AtomicBool::new(false));
        let (late, late_done, wait) = (stop.clone(), done.clone(), (planned.expires_ms - sent).max(1_000) as u64);
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(wait)).await;
            if !late_done.load(Ordering::SeqCst) {
                cx.background_spawn(async move { late.stop(); }).detach();
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut call = None;
            while let Some(event) = events.next().await {
                match event {
                    LiveEvent::Call(usage) => {
                        call = Some(usage);
                        cx.background_spawn({
                            let stop = stop.clone();
                            async move { stop.stop(); }
                        })
                        .detach();
                        break;
                    }
                    LiveEvent::Permission(ask) => {
                        let _ = ask.reply.send(None);
                    }
                    LiveEvent::Finished { .. } => break,
                    _ => {}
                }
            }
            done.store(true, Ordering::SeqCst);
            this.update(cx, |this, cx| this.pinged(chain, sent, call, cx)).ok();
        })
        .detach();
    }

    /// After a ping: the next step from it, unless it missed the cache or failed.
    fn pinged(&mut self, mut chain: Chain, sent: i64, call: Option<Usage>, cx: &mut Context<Self>) {
        self.keep.pinging.remove(&chain.key);
        if self.keep.chains.get(&chain.key) != Some(&chain.id) {
            cx.notify();
            return;
        }
        let title = self.summaries.iter().find(|s| s.key == chain.key).map_or_else(|| chain.key.id.clone(), |s| session_title(s));
        let Some(usage) = call else {
            self.keep.chains.remove(&chain.key);
            self.status = Some(t("autocompact.ping_failed").replace("{title}", &title));
            cx.notify();
            return;
        };
        let cost = pricing::price_of(&chain.model).map_or(chain.bet.ping, |price| price.cost(&usage));
        chain.pings += 1;
        chain.spent += cost;
        // A ping that wrote the context again found nothing to keep: the next would not either.
        if !hit(&usage, chain.context) {
            self.keep.chains.remove(&chain.key);
            self.status = Some(t("autocompact.missed").replace("{title}", &title));
            cx.notify();
            return;
        }
        self.keep.pinged.insert(chain.key.clone(), sent);
        self.status = Some(t("autocompact.pinged").replace("{title}", &title).replace("{usd}", &super::cost_view::money(cost)));
        self.plan_step(chain, sent, cx);
        cx.notify();
    }

    /// When the last ping of `key` that found the cache went out, for the cost panel.
    pub(super) fn last_ping(&self, key: &SessionKey) -> Option<i64> {
        self.keep.pinged.get(key).copied()
    }

    /// Whether a keep-warm ping call is currently running for `key`.
    pub(super) fn is_pinging(&self, key: &SessionKey) -> bool {
        self.keep.pinging.contains(key)
    }

    /// The open session, its switch on and nothing kept for it: a chain from its history,
    /// with the model it ran on, so the pings find the cache its last call left.
    pub(super) fn keep_from_history(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let key = open.summary.key.clone();
        if key.harness != HarnessKind::Claude || key.id.is_empty() || !self.keep_enabled(&key) || self.keep.chains.contains_key(&key) {
            return;
        }
        if self.runs.iter().any(|run| run.key == key && !run.finished) {
            return;
        }
        let Some(model) = open.model.clone().or_else(|| open.summary.model.clone()) else { return };
        let Some(usage) = open.last_usage.or_else(|| (open.breakdown.total > 0).then_some(Usage { input: open.breakdown.total, ..Default::default() })) else {
            return;
        };
        let Some(request_ms) = open.last_request_ms.or(open.last_call_ms).filter(|ms| *ms > 0) else { return };
        if self.keep.from_history.get(&key) == Some(&request_ms) {
            return;
        }
        // A turn of the window as new as the history (its clock a little later) plans the same.
        if self.keep.last_turns.get(&key).is_some_and(|(_, turn)| turn.last_request_ms.is_some_and(|ms| ms >= request_ms - 60_000)) {
            return;
        }
        let total = open.usage;
        let summary = open.summary.clone();
        let Ok(mut spec) = self.spec_for(&summary, String::new(), cx) else { return };
        spec.model = Some(model.clone());
        let turn = Transcript { model: Some(model), last_usage: Some(usage), last_request_ms: Some(request_ms), total_usage: total, ..Transcript::default() };
        self.keep.from_history.insert(key.clone(), request_ms);
        self.keep.last_turns.insert(key.clone(), (spec, turn));
        self.end_chain(&key);
        self.start_chain(&key, cx);
        cx.notify();
    }

    /// The step planned for the open session, for the cost panel.
    pub(super) fn planned_compact(&self, key: &SessionKey) -> Option<&Planned> {
        self.keep.planned.iter().find(|planned| planned.chain.key == *key)
    }

    pub(super) fn set_auto_compact_min(&mut self, min: f64, cx: &mut Context<Self>) {
        self.keep.min = min;
        let _ = self.lib().set_setting("live.auto_compact", &min.to_string());
        self.replan(cx);
    }

    pub(super) fn set_keep_compact(&mut self, compact: bool, cx: &mut Context<Self>) {
        self.keep.compact = compact;
        let _ = self.lib().set_setting("live.keep_compact", if compact { "1" } else { "0" });
        self.replan(cx);
    }

    /// After a change of the settings: every planned step again, and chains for sessions
    /// that had none.
    fn replan(&mut self, cx: &mut Context<Self>) {
        let mut planned = std::mem::take(&mut self.keep.planned);
        let mut dropped = Vec::new();
        planned.retain_mut(|planned| {
            let chain = &planned.chain;
            match next_step(&chain.bet, self.threshold_for(&chain.key), self.keep.compact, chain.pings, chain.spent) {
                Some(step) => {
                    planned.step = step;
                    true
                }
                None => {
                    dropped.push(chain.key.clone());
                    false
                }
            }
        });
        for key in dropped {
            self.keep.chains.remove(&key);
        }
        self.keep.planned = planned;
        let keys: Vec<SessionKey> = self.keep.last_turns.keys().filter(|key| !self.keep.planned.iter().any(|planned| planned.chain.key == **key)).cloned().collect();
        for key in keys {
            self.end_chain(&key);
            self.start_chain(&key, cx);
        }
        self.keep_from_history(cx);
        cx.notify();
    }

    /// Effective cold-cost threshold for `key`: `None` is disabled, `Some(0.0)` means enabled
    /// for this session regardless of global dollar threshold.
    pub(super) fn threshold_for(&self, key: &SessionKey) -> Option<f64> {
        session_threshold(self.keep.switches.get(&key.encode()).copied(), self.keep.min)
    }

    /// Whether keep-warm cache is enabled for `key` (per-session switch or global setting).
    pub(super) fn keep_enabled(&self, key: &SessionKey) -> bool {
        self.threshold_for(key).is_some()
    }

    /// The switch of one session: off ends its chain, on starts one immediately from its last turn
    /// or loaded history.
    pub(super) fn set_session_auto_compact(&mut self, key: &SessionKey, on: bool, cx: &mut Context<Self>) {
        self.keep.switches.insert(key.encode(), on);
        if let Ok(text) = serde_json::to_string(&self.keep.switches) {
            let _ = self.lib().set_setting("live.auto_compact_sessions", &text);
        }
        self.end_chain(key);
        if on {
            self.keep.from_history.remove(key);
            self.start_chain(key, cx);
            // If `last_turns` held a stale entry (e.g. cold cache before a terminal turn),
            // let `keep_from_history` try the open session's fresher history too.
            if !self.keep.chains.contains_key(key) {
                self.keep.last_turns.remove(key);
            }
            self.keep_from_history(cx);
        }
        cx.notify();
    }

    /// Why a session kept while away has nothing planned right now.
    pub(super) fn compact_wait_reason(&self, key: &SessionKey) -> String {
        if self.runs.iter().any(|run| run.key == *key && !run.finished) {
            return t("autocompact.running").to_owned();
        }
        if self.keep.let_go.contains(key) {
            return t("autocompact.let_go").to_owned();
        }
        let mut bet = self.keep.last_turns.get(key).and_then(|(spec, turn)| {
            let model = turn.model.clone().or_else(|| spec.model.clone())?;
            pricing::compact_bet(&model, turn.last_usage?.context(), turn.total_usage.cache_write_long > 0)
        });
        let mut cache_cold = false;
        if let Some(open) = self.open.as_ref().filter(|o| o.summary.key == *key) {
            let model = open.model.clone().or_else(|| open.summary.model.clone());
            if bet.is_none()
                && let Some(model) = &model
                && let Some(context) = open.last_usage.map(|u| u.context()).or_else(|| (open.breakdown.total > 0).then_some(open.breakdown.total))
            {
                bet = pricing::compact_bet(model, context, open.usage.cache_write_long > 0);
            }
            let last = self.last_ping(key).into_iter().chain(open.last_request_ms).chain(open.last_call_ms).max();
            if let (Some(model), Some(last)) = (model, last)
                && matches!(pricing::cache_state(&model, &open.usage, last, now_ms()), Some(CacheState::Cold { .. }))
            {
                cache_cold = true;
            }
        }
        if cache_cold {
            return t("autocompact.cache_gone").to_owned();
        }
        match bet {
            Some(bet) if next_step(&bet, self.threshold_for(key), self.keep.compact, 0, 0.0).is_none() => {
                t("autocompact.not_worth").replace("{usd}", &super::cost_view::money(bet.let_go().max(0.0)))
            }
            Some(_) => t("autocompact.cache_gone").to_owned(),
            None => t("autocompact.waiting").to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_PINGS, Step, compacts, hit, next_step, pays, session_threshold};
    use model::Usage;
    use model::pricing::{CompactBet, compact_bet};

    #[test]
    fn a_compaction_must_save_the_threshold_and_its_own_cost() {
        let bet = |cold_turn, compact_now, after| CompactBet { cold_turn, compact_now, after, ping: 0.05 };
        assert!(pays(&bet(1.0, 0.24, 0.15), Some(0.25)), "saves 0.61");
        assert!(!pays(&bet(0.25, 0.06, 0.11), Some(0.25)), "saves 0.08: not worth a compaction");
        assert!(!pays(&bet(0.60, 0.30, 0.05), Some(0.25)), "saves 0.25 but no more than it costs");
        assert!(pays(&bet(0.25, 0.06, 0.11), Some(0.0)), "explicit session toggle allows any net saving");
        assert!(!pays(&bet(4.0, 0.5, 0.2), None), "off");
        assert!(compacts("/compact keep the plan") && !compacts("compact the code"));
    }

    /// Pings go on while together they cost no more than giving up; then the compaction.
    #[test]
    fn pings_last_while_they_cost_less_than_giving_up() {
        // Away costs 1.00 more; a compaction 0.30 more; a ping 0.10.
        let bet = CompactBet { cold_turn: 1.10, compact_now: 0.25, after: 0.15, ping: 0.10 };
        assert_eq!(next_step(&bet, Some(0.25), true, 0, 0.0), Some(Step::Ping));
        assert_eq!(next_step(&bet, Some(0.25), true, 2, 0.20), Some(Step::Ping));
        assert_eq!(next_step(&bet, Some(0.25), true, 3, 0.30), Some(Step::Compact), "a fourth ping would cost more than the compaction");
        // Without compactions the pings go on up to what letting go costs.
        assert_eq!(next_step(&bet, Some(0.25), false, 3, 0.30), Some(Step::Ping));
        assert_eq!(next_step(&bet, Some(0.25), false, 9, 0.95), None, "then the cache goes");
        assert_eq!(next_step(&bet, Some(0.25), false, MAX_PINGS, 0.0), None);
        assert_eq!(next_step(&bet, None, true, 0, 0.0), None, "off");
        // Being away costs less than the global threshold: nothing automatically.
        let small = CompactBet { cold_turn: 0.12, compact_now: 0.05, after: 0.04, ping: 0.01 };
        assert_eq!(next_step(&small, Some(0.25), true, 0, 0.0), None);
        // When explicitly turned on for this session, even a small context is kept warm.
        assert_eq!(next_step(&small, Some(0.0), true, 0, 0.0), Some(Step::Ping));
    }

    /// On real prices a big Sonnet context gets a few pings, then a compaction.
    #[test]
    fn a_big_context_gets_pings_then_a_compaction() {
        let bet = compact_bet("claude-sonnet-5-5", 300_000, false).unwrap();
        let mut steps = Vec::new();
        let (mut pings, mut spent) = (0, 0.0);
        while let Some(step) = next_step(&bet, Some(0.25), true, pings, spent) {
            steps.push(step);
            if step == Step::Compact {
                break;
            }
            pings += 1;
            spent += bet.ping;
        }
        assert!(steps.len() >= 2 && steps.last() == Some(&Step::Compact), "{steps:?} {bet:?}");
    }

    #[test]
    fn a_ping_that_wrote_the_context_again_missed() {
        let usage = |cache_read, cache_write| Usage { input: 2, output: 4, cache_read, cache_write, cache_write_long: 0 };
        assert!(hit(&usage(35_870, 135), 35_872));
        assert!(!hit(&usage(0, 35_900), 35_872));
    }

    /// A compaction that could not start leaves no mark: what fails later in its session is
    /// the session's own, not a compaction that never ran.
    #[test]
    fn a_compaction_that_failed_to_start_is_forgotten() {
        use model::{EnvId, HarnessKind, SessionKey};
        let key = |id: &str| SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: id.into() };
        let mut keep = super::Keep::new(0.25, true, Default::default());
        keep.compacting.insert(key("a"));
        keep.compacting.insert(key("b"));
        keep.start_failed(&key("a"));
        assert!(!keep.compacting.contains(&key("a")));
        assert!(keep.compacting.contains(&key("b")), "another session's compaction stays");
    }

    #[test]
    fn a_session_switch_overrides_the_settings() {
        assert_eq!(session_threshold(None, 0.5), Some(0.5));
        assert_eq!(session_threshold(None, 0.0), None);
        assert_eq!(session_threshold(Some(false), 0.5), None);
        assert_eq!(session_threshold(Some(true), 0.5), Some(0.0));
        assert_eq!(session_threshold(Some(true), 0.0), Some(0.0));
    }
}

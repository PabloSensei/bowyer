//! The cost of the open session, what the next turn and a compaction would cost, and
//! whether the prompt cache still holds the context.

use model::pricing::{self, CacheState};
use ui_kit::prelude::*;
use ui_kit::*;

use super::{MONO, Shell, now_ms, section_body};
use crate::i18n::t;

pub(super) fn money(usd: f64) -> String {
    match usd {
        u if u >= 100.0 => format!("${u:.0}"),
        u if u >= 1.0 => format!("${u:.2}"),
        u if u >= 0.01 => format!("${u:.3}"),
        u => format!("${u:.4}"),
    }
}

/// How many times `cold` is `hot`: "×12" or "×1.4".
fn times(cold: f64, hot: f64) -> String {
    match cold / hot {
        r if !r.is_finite() => "—".into(),
        r if r >= 10.0 => format!("×{r:.0}"),
        r => format!("×{r:.1}"),
    }
}

fn duration(ms: i64) -> String {
    let minutes = ms / 60_000;
    match minutes {
        0 => format!("{}s", ms / 1000),
        m if m < 60 => format!("{m} min"),
        m if m < 60 * 48 => format!("{}h {}m", m / 60, m % 60),
        m => format!("{}d", m / (60 * 24)),
    }
}

/// Exact countdown with seconds while under an hour, so the keep-warm timer ticks live.
fn countdown(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        duration(ms)
    }
}

impl Shell {
    pub(super) fn render_cost(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let Some(open) = &self.open else { return div().into_any_element() };
        // A running turn's tokens count too, until the history read after it replaces them.
        let mut buckets = open.usage_by_model.clone();
        let mut reported = open.cost_usd;
        let mut last_call = open.last_call_ms;
        let mut context = open.breakdown.total;
        let live_turn = self.live().filter(|live| !live.finished).and_then(|live| live.turn.as_ref());
        if let Some(turn) = live_turn {
            for (bucket, usage) in &turn.usage_by_model {
                match buckets.iter_mut().find(|(name, _)| name == bucket) {
                    Some((_, sum)) => sum.add(usage),
                    None => buckets.push((bucket.clone(), *usage)),
                }
            }
            if let Some(cost) = turn.cost_usd {
                *reported.get_or_insert(0.0) += cost;
            }
            // The stream's lines may carry no time (0): the request time is by this clock.
            last_call = turn.last_request_ms.or(turn.last_call_ms.filter(|ms| *ms > 0)).or(last_call);
            context = turn.last_usage.map_or(context, |u| u.context());
        }
        let (computed, complete) = pricing::session_cost(&buckets);
        // On a subscription the sums are what the tokens would cost at API prices, and the
        // harness's own sum is its estimate: neither is billed.
        let account = (open.summary.key.env.clone(), open.summary.key.harness.clone());
        let plan = matches!(self.plans.get(&account).and_then(|state| state.plan.as_ref()), Some(live::usage::Plan::Limits { .. }));
        let model = open.model.clone().or_else(|| open.summary.model.clone()).unwrap_or_default();
        let priced = pricing::price_of(&model).is_some();

        let headline = div()
            .flex()
            .items_end()
            .gap(px(8.))
            .child(div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child(if priced || computed > 0.0 {
                money(computed)
            } else {
                "—".into()
            }))
            .child(div().flex_1().min_w_0().pb(px(3.)).text_size(px(12.)).text_color(theme.text_muted).child(if priced || computed > 0.0 {
                format!("{}{}", t(if plan { "cost.computed_plan" } else { "cost.computed" }), if complete { "" } else { " *" })
            } else {
                t("price.unknown").to_owned()
            }));

        let row = |label: &str, value: String, color: Option<Hsla>| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .text_size(px(12.))
                .child(div().text_color(theme.text_secondary).child(label.to_owned()))
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .when_some(color, |this, color| this.text_color(color))
                        .child(value),
                )
        };

        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(reported) = reported {
            let note = if reported == 0.0 { t("cost.subscription").to_owned() } else { money(reported) };
            rows.push(row(t(if plan { "cost.reported_plan" } else { "cost.reported" }), note, None).into_any_element());
        }
        let total_usage = {
            let mut sum = model::Usage::default();
            for (_, usage) in &buckets {
                sum.add(usage);
            }
            sum
        };
        let long_cache = total_usage.cache_write_long > 0;
        // A ping of the window read the cache later than the session's last call.
        if let Some(pinged) = self.last_ping(&open.summary.key) {
            last_call = Some(last_call.map_or(pinged, |last| last.max(pinged)));
        }
        let state = last_call.and_then(|last| pricing::cache_state(&model, &total_usage, last, now_ms()));
        let (cache_text, cache_color, warm) = match state {
            Some(CacheState::Warm { left_ms, ttl_ms }) => (
                format!("● {} · {} {} ({})", t("cache.warm"), countdown(left_ms), t("cache.left"), duration(ttl_ms)),
                Some(theme.success),
                Some(true),
            ),
            Some(CacheState::Cold { since_ms }) => (
                format!("○ {} · {} {}", t("cache.cold"), t("cache.expired"), duration(since_ms)),
                Some(theme.text_muted),
                Some(false),
            ),
            Some(CacheState::Automatic { idle_ms }) => (format!("◐ {} · {}", t("cache.auto"), duration(idle_ms)), None, None),
            None => (t("cache.unknown").to_owned(), Some(theme.text_muted), None),
        };
        rows.push(row(t("cache"), cache_text, cache_color).into_any_element());
        // A Claude session on a cache with a known life: its switch of the compaction before
        // the cache goes, and what is planned.
        let key = open.summary.key.clone();
        if key.harness == model::HarnessKind::Claude && !key.id.is_empty() && warm.is_some() {
            let on = self.keep_enabled(&key);
            let toggled = key.clone();
            rows.push(
                checkbox_row("auto-compact-session", t("settings.auto_compact"), on, &theme)
                    .text_size(px(12.))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_session_auto_compact(&toggled, !on, cx)))
                    .into_any_element(),
            );
            if on {
                if self.is_pinging(&key) {
                    rows.push(row(t("autocompact.label"), t("autocompact.pinging").to_owned(), Some(theme.accent)).into_any_element());
                } else {
                    match self.planned_compact(&key) {
                        Some(planned) => {
                            let left = (planned.starts_ms - now_ms()).max(0);
                            let chain = &planned.chain;
                            let mut text = match planned.step {
                                super::auto_compact::Step::Ping => t("autocompact.ping").replace("{time}", &countdown(left)),
                                super::auto_compact::Step::Compact => t("autocompact.plan").replace("{time}", &countdown(left)).replace("{usd}", &money(chain.bet.saving())),
                            };
                            if chain.pings > 0 {
                                text.push_str(&t("autocompact.so_far").replace("{n}", &chain.pings.to_string()).replace("{usd}", &money(chain.spent)));
                            }
                            rows.push(row(t("autocompact.label"), text, Some(theme.accent)).into_any_element());
                        }
                        None => rows.push(div().pl(px(22.)).text_size(px(11.)).text_color(theme.text_muted).child(self.compact_wait_reason(&key)).into_any_element()),
                    }
                }
            }
        }

        let both = |f: &dyn Fn(bool) -> Option<f64>| -> Option<String> {
            match warm {
                Some(true) => Some(format!("{} ({})", money(f(true)?), t("cache.warm"))),
                Some(false) => Some(format!("{} ({})", money(f(false)?), t("cache.cold"))),
                None => Some(format!("{} … {}", money(f(true)?), money(f(false)?))),
            }
        };
        if context > 0 {
            if let Some(text) = both(&|w| pricing::context_cost(&model, context, w, long_cache)) {
                rows.push(row(t("cost.next_turn"), text, None).into_any_element());
            }
            if let Some(text) = both(&|w| pricing::compact_cost(&model, context, w, long_cache)) {
                rows.push(row(t("cost.compact"), format!("≈ {text}"), None).into_any_element());
            }
            // While the cache holds, the same turn and compaction once it is gone: what the
            // warm cache saves.
            if warm == Some(true) {
                let cold = |label: &str, f: &dyn Fn(bool) -> Option<f64>, approx: &str| {
                    let (hot, cold) = (f(true)?, f(false)?);
                    Some(row(label, format!("{approx}{} · {}", money(cold), times(cold, hot)), Some(theme.text_muted)).into_any_element())
                };
                let turn = cold(t("cost.cold_turn"), &|w| pricing::context_cost(&model, context, w, long_cache), "");
                let compact = cold(t("cost.cold_compact"), &|w| pricing::compact_cost(&model, context, w, long_cache), "≈ ");
                if turn.is_some() || compact.is_some() {
                    rows.push(
                        div().pt(px(2.)).text_size(px(11.)).text_color(theme.text_muted).child(t("cost.cold_title").to_owned()).into_any_element(),
                    );
                    rows.extend(turn);
                    rows.extend(compact);
                }
            }
        }
        let active_keep = self.planned_compact(&key).is_some() || self.is_pinging(&key);
        if active_keep || matches!(state, Some(CacheState::Warm { left_ms, .. }) if left_ms < 60_000) {
            self.repaint_after(std::time::Duration::from_secs(1), cx);
        } else if state.is_some_and(|s| matches!(s, CacheState::Warm { .. })) {
            self.repaint_after(std::time::Duration::from_secs(10), cx);
        }

        let body = section_body().child(headline).child(div().flex().flex_col().gap(px(6.)).children(rows));
        self.fold("cost", t("cost.session"), None, body, cx)
    }
}

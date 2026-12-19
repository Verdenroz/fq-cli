use std::collections::HashSet;

use finance_query::Interval;
use finance_query::backtesting::condition::{Condition, HtfIndicatorSpec};
use finance_query::backtesting::refs::htf;
use finance_query::backtesting::{Result, Signal, Strategy, StrategyContext};
use finance_query::indicators::Indicator;

use super::types::{
    BuiltCondition, BuiltIndicator, CompareTarget, ComparisonType, ConditionGroup, LogicalOp,
    LongOrderType, ShortOrderType,
};

/// Relative tolerance for floating-point equality comparisons in strategy conditions.
/// Uses a relative epsilon so comparisons remain meaningful for both penny stocks
/// and high-priced assets (e.g. BRK-A ~$700k, BTC ~$90k).
const FLOAT_EPSILON: f64 = 1e-6;

/// A strategy built at runtime from the TUI's entry/exit condition groups.
///
/// The engine pre-computes all required indicators and passes them via
/// `StrategyContext::indicator()`. This strategy reads those values and
/// evaluates the user-defined conditions each bar.
#[derive(Clone)]
pub struct DynamicStrategy {
    pub name: String,
    pub entry: ConditionGroup,
    pub exit: ConditionGroup,
    pub short_entry: Option<ConditionGroup>,
    pub short_exit: Option<ConditionGroup>,
    /// Regime filter: if non-empty, all conditions must pass for entry signals to fire.
    pub regime: ConditionGroup,
    /// Number of bars to skip before generating signals.
    pub warmup_bars: usize,
    /// Conditions that trigger a scale-in (pyramid add) while in a position.
    pub scale_in: ConditionGroup,
    /// Fraction of current portfolio equity to allocate when scaling in (0.0–1.0).
    pub scale_in_fraction: f64,
    /// Conditions that trigger a partial exit (scale-out) while in a position.
    pub scale_out: ConditionGroup,
    /// Fraction of current position quantity to close when scaling out (0.0–1.0).
    pub scale_out_fraction: f64,
    /// Entry order type for long positions.
    pub entry_order_type: LongOrderType,
    /// Price offset fraction (stop trigger) for limit/stop long entries.
    pub entry_price_offset_pct: f64,
    /// Gap above the stop price for `StopLimitAbove` orders (fraction).
    /// `limit_price = stop_price * (1 + gap)`. Unused for other order types.
    pub entry_stop_limit_gap_pct: f64,
    /// Bars until a pending long entry order expires. None = GTC.
    pub entry_expires_bars: Option<usize>,
    /// Per-trade stop-loss override for long entries.
    pub entry_bracket_sl: Option<f64>,
    /// Per-trade take-profit override for long entries.
    pub entry_bracket_tp: Option<f64>,
    /// Per-trade trailing-stop override for long entries.
    pub entry_bracket_trail: Option<f64>,
    /// Entry order type for short positions.
    pub short_order_type: ShortOrderType,
    /// Price offset fraction for limit/stop short entries.
    pub short_price_offset_pct: f64,
    /// Bars until a pending short entry order expires. None = GTC.
    pub short_expires_bars: Option<usize>,
    /// Per-trade stop-loss override for short entries.
    pub short_bracket_sl: Option<f64>,
    /// Per-trade take-profit override for short entries.
    pub short_bracket_tp: Option<f64>,
    /// Per-trade trailing-stop override for short entries.
    pub short_bracket_trail: Option<f64>,
}

impl DynamicStrategy {
    pub fn new(name: String, entry: ConditionGroup, exit: ConditionGroup) -> Self {
        Self {
            name,
            entry,
            exit,
            short_entry: None,
            short_exit: None,
            regime: ConditionGroup::default(),
            warmup_bars: 0,
            scale_in: ConditionGroup::default(),
            scale_in_fraction: 0.25,
            scale_out: ConditionGroup::default(),
            scale_out_fraction: 0.50,
            entry_order_type: LongOrderType::Market,
            entry_price_offset_pct: 0.005,
            entry_stop_limit_gap_pct: 0.002,
            entry_expires_bars: None,
            entry_bracket_sl: None,
            entry_bracket_tp: None,
            entry_bracket_trail: None,
            short_order_type: ShortOrderType::Market,
            short_price_offset_pct: 0.005,
            short_expires_bars: None,
            short_bracket_sl: None,
            short_bracket_tp: None,
            short_bracket_trail: None,
        }
    }
}

impl Strategy for DynamicStrategy {
    fn name(&self) -> &str {
        &self.name
    }

    fn required_indicators(&self) -> Vec<Indicator> {
        let mut result = Vec::new();

        let groups: [Option<&ConditionGroup>; 7] = [
            Some(&self.entry),
            Some(&self.exit),
            self.short_entry.as_ref(),
            self.short_exit.as_ref(),
            Some(&self.regime),
            Some(&self.scale_in),
            Some(&self.scale_out),
        ];

        for group in groups.into_iter().flatten() {
            for cond in &group.conditions {
                if cond.htf_interval.is_none() {
                    collect_indicator(&cond.indicator, &mut result);
                    if let CompareTarget::Indicator(ref other) = cond.target {
                        collect_indicator(other, &mut result);
                    }
                }
            }
        }

        result
    }

    fn htf_requirements(&self) -> Vec<HtfIndicatorSpec> {
        let mut requirements = Vec::new();
        let mut seen = HashSet::new();

        let groups: [Option<&ConditionGroup>; 7] = [
            Some(&self.entry),
            Some(&self.exit),
            self.short_entry.as_ref(),
            self.short_exit.as_ref(),
            Some(&self.regime),
            Some(&self.scale_in),
            Some(&self.scale_out),
        ];

        for group in groups.into_iter().flatten() {
            for cond in &group.conditions {
                if let Some(interval) = cond.htf_interval {
                    collect_htf_indicator(interval, &cond.indicator, &mut requirements, &mut seen);
                    if let CompareTarget::Indicator(ref other) = cond.target {
                        collect_htf_indicator(interval, other, &mut requirements, &mut seen);
                    }
                }
            }
        }

        requirements.sort_by(|a, b| a.htf_key.cmp(&b.htf_key));
        requirements
    }

    fn warmup_period(&self) -> usize {
        self.warmup_bars
    }

    fn on_candle(&self, ctx: &StrategyContext) -> Result<Signal> {
        let price = ctx.close();
        let ts = ctx.timestamp();
        let has_pos = ctx.has_position();

        // Check regime filter — suppresses ALL entry signals when it fails.
        let regime_ok = self.regime.conditions.is_empty() || eval_group(&self.regime, ctx);

        // Priority 1: full exit (not gated by regime filter).
        if has_pos {
            if ctx.is_long() && eval_group(&self.exit, ctx) {
                return Ok(Signal::exit(ts, price).tag("exit"));
            }
            if ctx.is_short()
                && let Some(ref sx) = self.short_exit
                && eval_group(sx, ctx)
            {
                return Ok(Signal::exit(ts, price).tag("short_exit"));
            }

            // Priority 2: partial exit (scale-out).
            if !self.scale_out.conditions.is_empty() && eval_group(&self.scale_out, ctx) {
                return Ok(Signal::scale_out(ts, price, self.scale_out_fraction)?.tag("scale_out"));
            }

            // Priority 3: add to position (scale-in).
            if !self.scale_in.conditions.is_empty() && eval_group(&self.scale_in, ctx) {
                return Ok(Signal::scale_in(ts, price, self.scale_in_fraction)?.tag("scale_in"));
            }
        } else if regime_ok {
            if eval_group(&self.entry, ctx) {
                let offset = self.entry_price_offset_pct;
                let mut sig = match self.entry_order_type {
                    LongOrderType::Market => Signal::long(ts, price),
                    LongOrderType::LimitBelow => {
                        Signal::buy_limit(ts, price, price * (1.0 - offset))
                    }
                    LongOrderType::StopAbove => Signal::buy_stop(ts, price, price * (1.0 + offset)),
                    LongOrderType::StopLimitAbove => {
                        let stop_price = price * (1.0 + offset);
                        let limit_price = stop_price * (1.0 + self.entry_stop_limit_gap_pct);
                        Signal::buy_stop_limit(ts, price, stop_price, limit_price)
                    }
                }
                .tag("entry");
                if let Some(n) = self.entry_expires_bars {
                    sig = sig.expires_in_bars(n);
                }
                if let Some(sl) = self.entry_bracket_sl {
                    sig = sig.stop_loss(sl)?;
                }
                if let Some(tp) = self.entry_bracket_tp {
                    sig = sig.take_profit(tp)?;
                }
                if let Some(tr) = self.entry_bracket_trail {
                    sig = sig.trailing_stop(tr)?;
                }
                return Ok(sig);
            }
            if let Some(ref se) = self.short_entry
                && eval_group(se, ctx)
            {
                let offset = self.short_price_offset_pct;
                let mut sig = match self.short_order_type {
                    ShortOrderType::Market => Signal::short(ts, price),
                    ShortOrderType::LimitAbove => {
                        Signal::sell_limit(ts, price, price * (1.0 + offset))
                    }
                    ShortOrderType::StopBelow => {
                        Signal::sell_stop(ts, price, price * (1.0 - offset))
                    }
                }
                .tag("short_entry");
                if let Some(n) = self.short_expires_bars {
                    sig = sig.expires_in_bars(n);
                }
                if let Some(sl) = self.short_bracket_sl {
                    sig = sig.stop_loss(sl)?;
                }
                if let Some(tp) = self.short_bracket_tp {
                    sig = sig.take_profit(tp)?;
                }
                if let Some(tr) = self.short_bracket_trail {
                    sig = sig.trailing_stop(tr)?;
                }
                return Ok(sig);
            }
        }

        Ok(Signal::hold())
    }
}

// ─── Condition evaluation ────────────────────────────────────────────────────

fn eval_group(group: &ConditionGroup, ctx: &StrategyContext) -> bool {
    if group.conditions.is_empty() {
        return false;
    }

    // Evaluate with proper operator precedence: AND binds tighter than OR.
    // Split conditions into OR-separated groups of AND-chains, then any
    // AND-chain being fully true makes the whole group true.
    //
    // Example: A AND B OR C AND D  =>  (A AND B) OR (C AND D)
    let results: Vec<bool> = group
        .conditions
        .iter()
        .map(|c| eval_condition(c, ctx))
        .collect();

    // Walk through combining AND-chains; short-circuit on OR boundaries.
    // We pair each result[i] (i >= 1) with conditions[i - 1].next_op — the
    // *preceding* condition's operator that joins result[i-1] to result[i].
    let mut and_accum = results[0];
    for (prev_cond, &result) in group.conditions.iter().zip(results.iter().skip(1)) {
        match prev_cond.next_op {
            LogicalOp::And => {
                and_accum = and_accum && result;
            }
            LogicalOp::Or => {
                if and_accum {
                    return true;
                }
                and_accum = result;
            }
        }
    }

    and_accum
}

fn eval_condition(cond: &BuiltCondition, ctx: &StrategyContext) -> bool {
    let Some(current) = indicator_value(&cond.indicator, cond.htf_interval, ctx) else {
        return false;
    };

    match &cond.target {
        CompareTarget::Value(threshold) => {
            eval_cmp_scalar(cond.comparison, current, *threshold, || {
                indicator_prev(&cond.indicator, cond.htf_interval, ctx)
            })
        }
        CompareTarget::Range(low, high) => {
            matches!(cond.comparison, ComparisonType::Between)
                && current >= *low
                && current <= *high
        }
        CompareTarget::Indicator(other) => {
            let Some(other_val) = indicator_value(other, cond.htf_interval, ctx) else {
                return false;
            };
            eval_cmp_ref(
                cond.comparison,
                current,
                other_val,
                || indicator_prev(&cond.indicator, cond.htf_interval, ctx),
                || indicator_prev(other, cond.htf_interval, ctx),
            )
        }
    }
}

fn eval_cmp_scalar(
    comp: ComparisonType,
    current: f64,
    threshold: f64,
    prev: impl Fn() -> Option<f64>,
) -> bool {
    match comp {
        ComparisonType::Above => current > threshold,
        ComparisonType::Below => current < threshold,
        ComparisonType::CrossesAbove => {
            prev().is_some_and(|p| p <= threshold && current > threshold)
        }
        ComparisonType::CrossesBelow => {
            prev().is_some_and(|p| p >= threshold && current < threshold)
        }
        ComparisonType::Between => false, // handled by Range branch above
        ComparisonType::Equals => {
            (current - threshold).abs() / threshold.abs().max(1.0) < FLOAT_EPSILON
        }
    }
}

fn eval_cmp_ref(
    comp: ComparisonType,
    current: f64,
    other: f64,
    prev_self: impl Fn() -> Option<f64>,
    prev_other: impl Fn() -> Option<f64>,
) -> bool {
    match comp {
        ComparisonType::Above => current > other,
        ComparisonType::Below => current < other,
        ComparisonType::CrossesAbove => match (prev_self(), prev_other()) {
            (Some(ps), Some(po)) => ps <= po && current > other,
            _ => false,
        },
        ComparisonType::CrossesBelow => match (prev_self(), prev_other()) {
            (Some(ps), Some(po)) => ps >= po && current < other,
            _ => false,
        },
        ComparisonType::Between => false, // Between requires a range, not a single indicator
        ComparisonType::Equals => (current - other).abs() / other.abs().max(1.0) < FLOAT_EPSILON,
    }
}

// ─── Indicator key / value helpers ──────────────────────────────────────────

/// Try to resolve a price-action code directly from the candle context.
/// Returns `None` for non-price-action codes (they use the indicator HashMap path).
fn price_action_value(code: &str, ctx: &StrategyContext) -> Option<f64> {
    match code {
        "close" => Some(ctx.close()),
        "open" => Some(ctx.open()),
        "high" => Some(ctx.high()),
        "low" => Some(ctx.low()),
        "volume" => Some(ctx.volume()),
        "typical_price" => {
            let c = ctx.current_candle();
            Some((c.high + c.low + c.close) / 3.0)
        }
        "median_price" => {
            let c = ctx.current_candle();
            Some((c.high + c.low) / 2.0)
        }
        "candle_range" => {
            let c = ctx.current_candle();
            Some(c.high - c.low)
        }
        "candle_body" => {
            let c = ctx.current_candle();
            Some((c.close - c.open).abs())
        }
        "is_bullish" => Some(if ctx.close() > ctx.open() { 1.0 } else { 0.0 }),
        "is_bearish" => Some(if ctx.close() < ctx.open() { 1.0 } else { 0.0 }),
        "price_change_pct" => ctx.previous_candle().map(|prev| {
            if prev.close != 0.0 {
                ((ctx.close() - prev.close) / prev.close) * 100.0
            } else {
                0.0
            }
        }),
        "gap_pct" => ctx.previous_candle().map(|prev| {
            if prev.close != 0.0 {
                ((ctx.open() - prev.close) / prev.close) * 100.0
            } else {
                0.0
            }
        }),
        _ => None,
    }
}

/// Previous-bar value for price-action codes.
fn price_action_prev(code: &str, ctx: &StrategyContext) -> Option<f64> {
    let prev = ctx.previous_candle()?;
    match code {
        "close" => Some(prev.close),
        "open" => Some(prev.open),
        "high" => Some(prev.high),
        "low" => Some(prev.low),
        "volume" => Some(prev.volume),
        "typical_price" => Some((prev.high + prev.low + prev.close) / 3.0),
        "median_price" => Some((prev.high + prev.low) / 2.0),
        "candle_range" => Some(prev.high - prev.low),
        "candle_body" => Some((prev.close - prev.open).abs()),
        "is_bullish" => Some(if prev.close > prev.open { 1.0 } else { 0.0 }),
        "is_bearish" => Some(if prev.close < prev.open { 1.0 } else { 0.0 }),
        "price_change_pct" => {
            // Requires the candle two bars ago
            let idx = ctx.index;
            if idx >= 2 {
                let two_prev = &ctx.candles[idx - 2];
                Some(if two_prev.close != 0.0 {
                    ((prev.close - two_prev.close) / two_prev.close) * 100.0
                } else {
                    0.0
                })
            } else {
                None
            }
        }
        "gap_pct" => {
            let idx = ctx.index;
            if idx >= 2 {
                let two_prev = &ctx.candles[idx - 2];
                Some(if two_prev.close != 0.0 {
                    ((prev.open - two_prev.close) / two_prev.close) * 100.0
                } else {
                    0.0
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn indicator_value(
    ind: &BuiltIndicator,
    htf_interval: Option<Interval>,
    ctx: &StrategyContext,
) -> Option<f64> {
    if let Some(interval) = htf_interval {
        ctx.indicator(&htf_indicator_key(interval, ind))
            .or_else(|| price_action_value(ind.indicator.code, ctx))
    } else {
        price_action_value(ind.indicator.code, ctx).or_else(|| ctx.indicator(&indicator_key(ind)))
    }
}

fn indicator_prev(
    ind: &BuiltIndicator,
    htf_interval: Option<Interval>,
    ctx: &StrategyContext,
) -> Option<f64> {
    if let Some(interval) = htf_interval {
        ctx.indicator_prev(&htf_indicator_key(interval, ind))
            .or_else(|| price_action_prev(ind.indicator.code, ctx))
    } else {
        price_action_prev(ind.indicator.code, ctx)
            .or_else(|| ctx.indicator_prev(&indicator_key(ind)))
    }
}

fn htf_indicator_key(interval: Interval, ind: &BuiltIndicator) -> String {
    format!("htf_{}_{}", interval.as_str(), indicator_key(ind))
}

fn indicator_key(ind: &BuiltIndicator) -> String {
    let Some(lib_ind) = indicator_to_lib(ind) else {
        let p0 = ind.param_values.first().copied().unwrap_or(0.0) as usize;
        return format!("{}_{}", ind.indicator.code, p0);
    };
    lib_ind.key(output_index(ind)).unwrap_or_default()
}

fn output_index(ind: &BuiltIndicator) -> usize {
    let out = ind.output.as_deref().unwrap_or("");
    match (ind.indicator.code, out) {
        ("macd", "signal") | ("stochastic" | "stochastic_rsi", "d") | ("aroon", "down") => 1,
        ("macd", "histogram") => 2,
        ("bollinger" | "donchian" | "keltner", "lower") => 2,
        ("bollinger" | "donchian" | "keltner", "upper") => 0,
        ("bollinger" | "donchian" | "keltner", _) => 1,
        ("ichimoku", "base") => 1,
        ("ichimoku", "leading_a") => 2,
        ("ichimoku", "leading_b") => 3,
        ("ichimoku", "lagging") => 4,
        ("bear_power" | "elder_bear", _) => 1,
        _ => 0,
    }
}

/// Map a `BuiltIndicator` to the `Indicator` needed for
/// `required_indicators()`. Returns `None` for price-action codes (no pre-computation
/// needed) and for unrecognised codes.
fn indicator_to_lib(ind: &BuiltIndicator) -> Option<Indicator> {
    let p = |i: usize| ind.param_values.get(i).copied().unwrap_or(0.0) as usize;
    let pf = |i: usize| ind.param_values.get(i).copied().unwrap_or(0.0);
    let lib_ind = match ind.indicator.code {
        // Price action — computed directly from ctx, no pre-computation needed
        "close" | "open" | "high" | "low" | "volume" | "typical_price" | "median_price"
        | "candle_range" | "candle_body" | "is_bullish" | "is_bearish" | "price_change_pct"
        | "gap_pct" => return None,
        // Moving averages
        "sma" => Indicator::sma(p(0)),
        "ema" => Indicator::ema(p(0)),
        "wma" => Indicator::wma(p(0)),
        "dema" => Indicator::dema(p(0)),
        "tema" => Indicator::tema(p(0)),
        "hma" => Indicator::hma(p(0)),
        "vwma" => Indicator::vwma(p(0)),
        "mcginley" => Indicator::mcginley_dynamic(p(0)),
        "alma" => Indicator::alma(p(0), pf(1), pf(2)),
        // Momentum oscillators
        "rsi" => Indicator::rsi(p(0)),
        "cci" => Indicator::cci(p(0)),
        "williams_r" => Indicator::williams_r(p(0)),
        "cmo" => Indicator::cmo(p(0)),
        "momentum" => Indicator::momentum(p(0)),
        "roc" => Indicator::roc(p(0)),
        "awesome_oscillator" => Indicator::awesome_oscillator(p(0), p(1)),
        "coppock_curve" => Indicator::coppock_curve(p(1), p(2), p(0)),
        // Trend
        "adx" => Indicator::adx(p(0)),
        "aroon" => Indicator::aroon(p(0)),
        "macd" => Indicator::macd(p(0), p(1), p(2)),
        "supertrend" => Indicator::supertrend(p(0), pf(1)),
        "parabolic_sar" => Indicator::parabolic_sar(pf(0), pf(1)),
        "ichimoku" => Indicator::ichimoku(p(0), p(1), p(1) * 2, p(2), p(3)),
        // Volatility
        "atr" => Indicator::atr(p(0)),
        "true_range" => Indicator::true_range(),
        "bollinger" => Indicator::bollinger_bands(p(0), pf(1)),
        "donchian" => Indicator::donchian_channels(p(0)),
        "keltner" => Indicator::keltner_channels(p(0), p(2), pf(1)),
        "choppiness_index" => Indicator::choppiness_index(p(0)),
        // Volume
        "mfi" => Indicator::mfi(p(0)),
        "cmf" => Indicator::cmf(p(0)),
        "obv" => Indicator::obv(),
        "vwap" => Indicator::vwap(),
        "chaikin_osc" => Indicator::chaikin_oscillator(),
        "accumulation_distribution" => Indicator::accumulation_distribution(),
        "balance_of_power" => {
            let period = p(0);
            Indicator::balance_of_power(if period > 0 { Some(period) } else { None })
        }
        // Stochastic
        "stochastic" => Indicator::stochastic(p(0), p(1), p(2)),
        "stochastic_rsi" => Indicator::stochastic_rsi(p(0), p(1), p(2), p(3)),
        "bull_power" | "bear_power" | "elder_bull" | "elder_bear" => Indicator::elder_ray(p(0)),
        _ => return None,
    };

    Some(lib_ind)
}

fn collect_indicator(ind: &BuiltIndicator, out: &mut Vec<Indicator>) {
    if let Some(lib_ind) = indicator_to_lib(ind)
        && !out.contains(&lib_ind)
    {
        out.push(lib_ind);
    }
}

#[derive(Clone)]
struct RequiresIndicator(Indicator);

impl Condition for RequiresIndicator {
    fn evaluate(&self, _ctx: &StrategyContext) -> bool {
        false
    }

    fn required_indicators(&self) -> Vec<Indicator> {
        vec![self.0.clone()]
    }

    fn description(&self) -> String {
        String::new()
    }
}

fn collect_htf_indicator(
    interval: Interval,
    ind: &BuiltIndicator,
    out: &mut Vec<HtfIndicatorSpec>,
    seen: &mut HashSet<String>,
) {
    if let Some(lib_ind) = indicator_to_lib(ind) {
        for spec in htf(interval, RequiresIndicator(lib_ind)).htf_requirements() {
            if seen.insert(spec.htf_key.clone()) {
                out.push(spec);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use finance_query::Interval;
    use finance_query::backtesting::Strategy;

    use crate::backtest::indicators::IndicatorDef;

    use super::{
        BuiltCondition, BuiltIndicator, CompareTarget, ComparisonType, ConditionGroup,
        DynamicStrategy, LogicalOp,
    };

    #[test]
    fn htf_requirements_deduplicate_by_scoped_key() {
        let rsi = BuiltIndicator {
            indicator: IndicatorDef::find("rsi"),
            param_values: vec![14.0],
            output: None,
        };
        let cond = BuiltCondition {
            indicator: rsi.clone(),
            comparison: ComparisonType::Above,
            target: CompareTarget::Value(50.0),
            htf_interval: Some(Interval::OneWeek),
            next_op: LogicalOp::And,
        };

        let strategy = DynamicStrategy {
            entry: ConditionGroup {
                conditions: vec![cond.clone(), cond],
            },
            ..DynamicStrategy::new(
                "HTF Test".to_string(),
                ConditionGroup::default(),
                ConditionGroup::default(),
            )
        };

        let reqs = strategy.htf_requirements();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].htf_key, "htf_1wk_rsi_14");
    }

    #[test]
    fn scoped_conditions_only_emit_htf_requirements() {
        let cond = BuiltCondition {
            indicator: BuiltIndicator {
                indicator: IndicatorDef::find("rsi"),
                param_values: vec![14.0],
                output: None,
            },
            comparison: ComparisonType::Above,
            target: CompareTarget::Value(50.0),
            htf_interval: Some(Interval::OneWeek),
            next_op: LogicalOp::And,
        };

        let strategy = DynamicStrategy::new(
            "Scoped RSI".to_string(),
            ConditionGroup {
                conditions: vec![cond],
            },
            ConditionGroup::default(),
        );

        let base_requirements = strategy.required_indicators();
        let htf_requirements = strategy.htf_requirements();

        assert!(base_requirements.is_empty());
        assert_eq!(htf_requirements.len(), 1);
        assert_eq!(htf_requirements[0].base_key, "rsi_14");
        assert_eq!(htf_requirements[0].htf_key, "htf_1wk_rsi_14");
    }
}

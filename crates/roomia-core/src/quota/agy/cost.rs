use crate::adapter::Effort;

const BASE_INPUT_TOKENS: u64 = 10_000;
const POINTS_PER_CALL: f64 = 1.0;
const POINTS_PER_1K_INPUT: f64 = 0.10;
const POINTS_PER_1K_OUTPUT: f64 = 0.22;

pub type Thinking = Effort;

/// Estimated cost in percentage points of agy's weekly allowance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CostRange {
    pub low: f64,
    pub high: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(
    clippy::enum_variant_names,
    reason = "WontFit is part of the preflight API"
)]
pub enum Fit {
    Fits,
    Tight,
    WontFit,
}

impl Fit {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Fits => "The upper cost estimate fits within the remaining agy weekly quota.",
            Self::Tight => "The call may exceed the remaining agy weekly quota.",
            Self::WontFit => "Even the lower cost estimate exceeds the remaining agy weekly quota.",
        }
    }
}

pub fn fits(range: CostRange, remaining_points: f64) -> Fit {
    if range.low > remaining_points {
        Fit::WontFit
    } else if range.high <= remaining_points {
        Fit::Fits
    } else {
        Fit::Tight
    }
}

/// Include prompt, history and expected tool results in `input_tokens`. The fixed charge
/// covers agy's roughly 10k-token base prompt separately. `expected_output_tokens` is the
/// estimated generated output before thinking. The upper estimate adds a planning allowance
/// for thinking, which agy bills at the output rate.
pub fn estimate_call_cost(
    input_tokens: u64,
    expected_output_tokens: u64,
    thinking: Thinking,
) -> CostRange {
    // The panel review used 8.2k thinking tokens. One medium review logged 31,164 thinking
    // tokens. The 429's reported input and visible output needed roughly 36k thinking-equivalent
    // tokens to account for 14 points. Round up for planning and leave more room at higher effort.
    // These scenarios have no measured coverage.
    let thinking_tokens = match thinking {
        Thinking::Low => 10_000,
        Thinking::Medium => 40_000,
        Thinking::High | Thinking::Xhigh | Thinking::Max | Thinking::Ultra => 80_000,
    };
    let low = points(1, input_tokens, expected_output_tokens);
    let high = low + output_points(thinking_tokens);
    CostRange { low, high }
}

/// Recorded agy input already includes the base prompt, which is covered by the fixed charge.
pub(super) fn extra_input(reported_input: u64, calls: u64) -> u64 {
    reported_input.saturating_sub(BASE_INPUT_TOKENS.saturating_mul(calls))
}

pub(super) fn points(calls: u64, input: u64, output: u64) -> f64 {
    calls as f64 * POINTS_PER_CALL
        + input as f64 / 1000.0 * POINTS_PER_1K_INPUT
        + output_points(output)
}

fn output_points(tokens: u64) -> f64 {
    tokens as f64 / 1000.0 * POINTS_PER_1K_OUTPUT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_the_panel_review_without_charging_the_base_input_twice() {
        // readings.csv. 97.84 -> 93.85 remaining, with 8.2k thinking in 9.5k output.
        let input = extra_input(18_800, 1);
        let actual_output_cost = points(1, input, 9_500);
        assert!((actual_output_cost - 3.97).abs() < 1e-9);
        assert!((actual_output_cost - 3.99).abs() < 0.03);

        let range = estimate_call_cost(input, 1_300, Thinking::Low);
        assert!((range.low - 2.166).abs() < 1e-9);
        assert!((range.high - 4.366).abs() < 1e-9);
        assert!(range.low < actual_output_cost && actual_output_cost < range.high);
    }

    #[test]
    fn flags_the_logged_medium_review_at_fourteen_points_left() {
        // Job q0daf. The 34,750 logged output tokens included 31,164 thinking tokens.
        let input = extra_input(124_255, 1);
        let range = estimate_call_cost(input, 3_586, Thinking::Medium);
        assert!((range.low - 13.21442).abs() < 1e-9);
        assert!((range.high - 22.01442).abs() < 1e-9);
        let retrospect = points(1, input, 34_750);
        assert!(14.0 < retrospect && retrospect < range.high);
        assert_eq!(fits(range, 14.0), Fit::Tight);
        assert_eq!(fits(range, 13.0), Fit::WontFit);
        assert_eq!(fits(range, range.low), Fit::Tight);
        assert_eq!(fits(range, range.high), Fit::Fits);
        assert!(fits(range, 14.0).reason().contains("may exceed"));
    }

    #[test]
    fn flags_the_429_scenario_even_with_partial_usage() {
        // Job b4g77. ERROR totals covered 60,110 uncached input and 2,253 output, of which
        // 1,292 was thinking. The account had about 14 points left at dispatch.
        let input = extra_input(60_110, 1);
        let range = estimate_call_cost(input, 961, Thinking::Medium);
        assert!((points(1, input, 2_253) - 6.50666).abs() < 1e-9);
        assert!((range.low - 6.22242).abs() < 1e-9);
        assert!((range.high - 15.02242).abs() < 1e-9);
        assert_eq!(fits(range, 14.0), Fit::Tight);
    }
}

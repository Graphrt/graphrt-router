//! Fitting the output limit of a request to what the wallet can hold.
//!
//! A hold is the worst case of a request: the whole input plus `max_tokens` of output at the
//! price of the model. A client that asks for a large `max_tokens` (32,000 at the price of the
//! dearest model is about Rp 29,000) is turned away by a wallet that could pay for the answer it
//! really gets (Rp 3,000 to 12,000). When the client asks for it (`x-graphrt-fit-output:
//! balance`, or the deployment made it the default), the router asks billing for a smaller hold
//! instead: the same request with a lower `max_tokens`, as large as the wallet can hold.
//!
//! The router knows no price. Billing says, in the refusal, what the hold would have cost and
//! what fits. The hold is a straight line of `max_tokens` (input part + price * tokens), so one
//! refusal gives an estimate and two give the line.
//!
//! The answer can be cut short at the new limit (`finish_reason: length`), which is why it is
//! only done on request. The balance cannot go negative either way: the smaller hold is a real
//! hold and billing still refuses one the wallet cannot cover.

/// Holds asked again after the first refusal, at most.
pub const MAX_RETRIES: usize = 3;

/// A hold that billing refused: how many output tokens it asked for and what it would cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub max_tokens: u64,
    pub requested_micro: i64,
}

/// The safety margin kept under what fits, in percent, for rounding in billing's price.
const MARGIN_PERCENT: i128 = 2;

/// The `max_tokens` to try after these refusals (oldest first), so that the hold is at most
/// `fits_micro`. `None` when nothing worth sending fits: no room at all, or under `min_tokens`.
/// Always lower than the last refused limit, so the loop ends.
pub fn next_limit(probes: &[Probe], fits_micro: i64, min_tokens: u64) -> Option<u64> {
    let last = *probes.last()?;
    if fits_micro <= 0 || last.requested_micro <= 0 || last.max_tokens == 0 {
        return None;
    }
    let target = i128::from(fits_micro) * (100 - MARGIN_PERCENT) / 100;
    let last_tokens = i128::from(last.max_tokens);
    let last_cost = i128::from(last.requested_micro);
    // Two refusals of different size give the line. One gives a guess that the whole hold is
    // output (a little too high, the next refusal corrects it).
    let line = probes
        .len()
        .checked_sub(2)
        .and_then(|i| probes.get(i))
        .filter(|prev| {
            prev.max_tokens != last.max_tokens && prev.requested_micro > last.requested_micro
        });
    let wanted = match line {
        Some(prev) => {
            let d_tokens = i128::from(prev.max_tokens) - last_tokens;
            let d_cost = i128::from(prev.requested_micro) - last_cost;
            last_tokens - (last_cost - target) * d_tokens / d_cost
        }
        None => last_tokens * target / last_cost,
    };
    // Always a step down, so a price that is not a line cannot make it loop.
    let wanted = wanted.min(last_tokens - 1);
    let wanted = u64::try_from(wanted).ok()?;
    (wanted >= min_tokens).then_some(wanted)
}

/// What a request was cut to, to be told to the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFit {
    /// What the client asked for.
    pub asked: u64,
    /// What the hold was made for, and what the model may write at most.
    pub granted: u64,
    /// `balance` (the wallet) or `trial_limit` (the per request limit of the free credit).
    pub limited_by: &'static str,
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// A price like billing's: `input` micro for the input, `per_token` micro per output token.
    fn cost(input: i64, per_token: i64, tokens: u64) -> i64 {
        input + per_token * i64::try_from(tokens).unwrap_or(0)
    }

    fn probe(input: i64, per_token: i64, tokens: u64) -> Probe {
        Probe {
            max_tokens: tokens,
            requested_micro: cost(input, per_token, tokens),
        }
    }

    /// Run the loop against a wallet the way the router does, with a straight line price.
    fn fit(
        input: i64,
        per_token: i64,
        asked: u64,
        available: i64,
        min: u64,
    ) -> Option<(u64, usize)> {
        let mut probes = vec![probe(input, per_token, asked)];
        for attempt in 1..=MAX_RETRIES {
            let next = next_limit(&probes, available, min)?;
            let p = probe(input, per_token, next);
            if p.requested_micro <= available {
                return Some((next, attempt));
            }
            probes.push(p);
        }
        None
    }

    #[test]
    fn the_round_17_numbers_fit_in_the_balance_that_was_refused() {
        // Rp 18.6k balance (micro), input part 7k, 0.65k per 1000 output tokens, asked 32,000.
        let (input, per_token, available) = (7_000_000, 650, 18_667_000);
        let asked = 32_000;
        assert!(
            cost(input, per_token, asked) > available,
            "the full hold is refused"
        );
        let (granted, tries) = fit(input, per_token, asked, available, 1_024).expect("fits");
        assert!(cost(input, per_token, granted) <= available);
        // Close to the most the wallet can hold: within 5 percent of it.
        let best = u64::try_from((available - input) / per_token).unwrap_or(0);
        assert!(granted * 100 >= best * 95, "{granted} of {best}");
        assert!(
            tries <= 2,
            "a straight line takes two corrections at most, took {tries}"
        );
    }

    #[test]
    fn it_is_exact_when_the_hold_is_all_output_and_close_when_the_input_is_big() {
        for input in [0, 1_000_000, 10_000_000, 15_000_000] {
            let per_token = 1_000;
            let available = 20_000_000;
            let (granted, _) = fit(input, per_token, 32_000, available, 1).expect("fits");
            assert!(
                cost(input, per_token, granted) <= available,
                "input {input}"
            );
            let best = u64::try_from((available - input) / per_token).unwrap_or(0);
            // The 2 percent margin is taken off the whole wallet, so a big input costs more of
            // the answer.
            assert!(
                granted * 100 >= best * 90,
                "input {input}: {granted} of {best}"
            );
        }
    }

    #[test]
    fn nothing_that_fits_under_the_minimum_is_sent() {
        // The input alone nearly fills the wallet: 500 tokens of room is not an answer.
        assert_eq!(fit(19_000_000, 1_000, 32_000, 19_500_000, 1_024), None);
        // No room at all, or no balance.
        assert_eq!(fit(20_000_000, 1_000, 32_000, 19_000_000, 1), None);
        assert_eq!(next_limit(&[probe(0, 1_000, 32_000)], 0, 1), None);
        assert_eq!(next_limit(&[probe(0, 1_000, 32_000)], -5, 1), None);
        assert_eq!(next_limit(&[], 100, 1), None);
    }

    #[test]
    fn every_step_is_lower_than_the_one_before_even_when_the_price_is_not_a_line() {
        // A refusal that does not shrink with the limit (a floor in billing's price): the loop
        // still goes down and ends.
        let flat = |t: u64| Probe {
            max_tokens: t,
            requested_micro: 9_000_000,
        };
        let mut probes = vec![flat(32_000)];
        let mut last = 32_000;
        for _ in 0..MAX_RETRIES {
            let Some(next) = next_limit(&probes, 5_000_000, 1) else {
                break;
            };
            assert!(next < last, "{next} is not under {last}");
            last = next;
            probes.push(flat(next));
        }
    }
}

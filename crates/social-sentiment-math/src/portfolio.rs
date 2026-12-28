//! Pure, zero-dependency equal-weight, capacity-capped paper-portfolio simulator.
//!
//! Converts settled triple-barrier signal outcomes into a realistic equity curve,
//! drawdown series, concurrent-slot utilization, and net profit factor after
//! configurable round-trip transaction costs.

/// Default starting paper-portfolio equity (`$10,000`).
pub const DEFAULT_INITIAL_EQUITY: f64 = 10_000.0;

/// Default maximum simultaneous open positions (`4` equal slots).
pub const DEFAULT_MAX_CONCURRENT_POSITIONS: usize = 4;

/// Default round-trip execution cost & slippage in basis points (`10 bps = 0.10%`).
pub const DEFAULT_ROUND_TRIP_COST_BPS: f64 = 10.0;

/// Configuration for [`simulate_paper_portfolio`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaperPortfolioConfig {
    pub initial_equity: f64,
    pub max_concurrent_positions: usize,
    pub round_trip_cost_bps: f64,
}

impl Default for PaperPortfolioConfig {
    fn default() -> Self {
        Self {
            initial_equity: DEFAULT_INITIAL_EQUITY,
            max_concurrent_positions: DEFAULT_MAX_CONCURRENT_POSITIONS,
            round_trip_cost_bps: DEFAULT_ROUND_TRIP_COST_BPS,
        }
    }
}

/// Settled trade input with Unix timestamps (seconds) and gross percentage return.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaperTrade {
    pub id: i64,
    pub entry_ts: i64,
    pub exit_ts: i64,
    pub realized_return_pct: f64,
}

/// Single point on the simulated paper-portfolio equity curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EquityPoint {
    pub ts: i64,
    pub equity: f64,
    pub drawdown_pct: f64,
    pub open_positions: usize,
}

/// Aggregate result of [`simulate_paper_portfolio`].
#[derive(Debug, Clone, PartialEq)]
pub struct PaperPortfolioSummary {
    pub initial_equity: f64,
    pub final_equity: f64,
    pub total_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub trades_taken: usize,
    pub trades_skipped_capacity: usize,
    pub peak_concurrent: usize,
    pub max_concurrent_positions: usize,
    pub round_trip_cost_bps: f64,
    pub net_profit_factor: Option<f64>,
    pub avg_net_trade_return_pct: Option<f64>,
    pub equity_curve: Vec<EquityPoint>,
}

/// Compute net fractional trade return after subtracting round-trip cost in basis points.
///
/// Returns `None` if either input is non-finite or `cost_bps < 0.0`. Floors the result
/// at `-1.0` (cannot lose more than 100% of allocated unlevered capital).
pub fn net_trade_return_fraction(realized_return_pct: f64, cost_bps: f64) -> Option<f64> {
    if !realized_return_pct.is_finite() || !cost_bps.is_finite() || cost_bps < 0.0 {
        return None;
    }
    let cost_pct = cost_bps / 100.0;
    let net_pct = realized_return_pct - cost_pct;
    let frac = net_pct / 100.0;
    if !frac.is_finite() {
        return None;
    }
    if frac < -1.0 {
        Some(-1.0)
    } else {
        Some(frac)
    }
}

/// Compute equal-weight capital allocation for one new slot out of remaining open slots.
///
/// Returns `0.0` when cash is non-finite/non-positive or no capacity remains.
pub fn compute_slot_allocation(cash: f64, open_count: usize, max_concurrent: usize) -> f64 {
    if !cash.is_finite() || cash <= 0.0 || max_concurrent == 0 || open_count >= max_concurrent {
        return 0.0;
    }
    let slots_left = (max_concurrent - open_count) as f64;
    let alloc = cash / slots_left;
    if !alloc.is_finite() || alloc < 0.0 {
        0.0
    } else if alloc > cash {
        cash
    } else {
        alloc
    }
}

/// Compute percentage drawdown from `peak_equity` to `current_equity`, bounded to `[0.0, 100.0]`.
pub fn compute_drawdown_pct(peak_equity: f64, current_equity: f64) -> f64 {
    if !peak_equity.is_finite()
        || !current_equity.is_finite()
        || peak_equity <= 0.0
        || current_equity >= peak_equity
    {
        return 0.0;
    }
    if current_equity <= 0.0 {
        return 100.0;
    }
    let dd = ((peak_equity - current_equity) / peak_equity) * 100.0;
    if !dd.is_finite() || dd < 0.0 {
        0.0
    } else if dd > 100.0 {
        100.0
    } else {
        dd
    }
}

#[derive(Debug, Clone, Copy)]
struct OpenPos {
    exit_ts: i64,
    allocated: f64,
    net_return_frac: f64,
}

struct PortfolioState {
    cash: f64,
    peak_equity: f64,
    max_drawdown_pct: f64,
    gross_win_dollars: f64,
    gross_loss_dollars: f64,
    equity_curve: Vec<EquityPoint>,
}

impl PortfolioState {
    fn settle_position(&mut self, pos: OpenPos, remaining_open: &[OpenPos]) {
        let raw_proceeds = pos.allocated * (1.0 + pos.net_return_frac);
        let proceeds = if raw_proceeds.is_finite() && raw_proceeds > 0.0 {
            raw_proceeds
        } else {
            0.0
        };
        let pnl = proceeds - pos.allocated;
        if pnl > 0.0 {
            self.gross_win_dollars += pnl;
        } else if pnl < 0.0 {
            self.gross_loss_dollars += -pnl;
        }
        self.cash += proceeds;

        let open_basis: f64 = remaining_open.iter().map(|p| p.allocated).sum();
        let marked_equity = self.cash + open_basis;
        if marked_equity.is_finite() && marked_equity > self.peak_equity {
            self.peak_equity = marked_equity;
        }
        let dd = compute_drawdown_pct(self.peak_equity, marked_equity);
        if dd > self.max_drawdown_pct {
            self.max_drawdown_pct = dd;
        }
        self.equity_curve.push(EquityPoint {
            ts: pos.exit_ts,
            equity: marked_equity,
            drawdown_pct: dd,
            open_positions: remaining_open.len(),
        });
    }
}

/// Simulate an equal-weight, capacity-capped paper portfolio over settled trades.
pub fn simulate_paper_portfolio(
    trades: &[PaperTrade],
    config: PaperPortfolioConfig,
) -> PaperPortfolioSummary {
    let initial_equity = if config.initial_equity.is_finite() && config.initial_equity > 0.0 {
        config.initial_equity
    } else {
        DEFAULT_INITIAL_EQUITY
    };
    let max_concurrent = config.max_concurrent_positions.max(1);
    let round_trip_cost_bps =
        if config.round_trip_cost_bps.is_finite() && config.round_trip_cost_bps >= 0.0 {
            config.round_trip_cost_bps
        } else {
            DEFAULT_ROUND_TRIP_COST_BPS
        };

    let mut ordered: Vec<(PaperTrade, f64)> = trades
        .iter()
        .filter_map(|t| {
            let net_frac = net_trade_return_fraction(t.realized_return_pct, round_trip_cost_bps)?;
            let normalized = PaperTrade {
                id: t.id,
                entry_ts: t.entry_ts,
                exit_ts: t.exit_ts.max(t.entry_ts),
                realized_return_pct: t.realized_return_pct,
            };
            Some((normalized, net_frac))
        })
        .collect();
    // Causal tie-breaking only: never inspect future `exit_ts` when selecting slots.
    ordered.sort_by_key(|(t, _)| (t.entry_ts, t.id));

    let mut state = PortfolioState {
        cash: initial_equity,
        peak_equity: initial_equity,
        max_drawdown_pct: 0.0,
        gross_win_dollars: 0.0,
        gross_loss_dollars: 0.0,
        equity_curve: Vec::new(),
    };
    let mut open: Vec<OpenPos> = Vec::new();
    let mut peak_concurrent = 0_usize;
    let mut trades_taken = 0_usize;
    let mut trades_skipped_capacity = 0_usize;
    let mut net_ret_pct_sum = 0.0_f64;

    for (trade, net_return_frac) in ordered {
        // Settle all positions that have closed on or before `trade.entry_ts`.
        let mut to_settle: Vec<OpenPos> = Vec::new();
        let mut still_open: Vec<OpenPos> = Vec::new();
        for pos in open.drain(..) {
            if pos.exit_ts <= trade.entry_ts {
                to_settle.push(pos);
            } else {
                still_open.push(pos);
            }
        }
        to_settle.sort_by_key(|p| p.exit_ts);
        open = still_open;

        // Track not-yet-settled positions from `to_settle` in marked equity as we step through them.
        for idx in 0..to_settle.len() {
            let pos = to_settle[idx];
            let mut remaining = Vec::with_capacity(open.len() + (to_settle.len() - idx - 1));
            remaining.extend_from_slice(&open);
            remaining.extend_from_slice(&to_settle[idx + 1..]);
            state.settle_position(pos, &remaining);
        }

        if open.len() >= max_concurrent || !state.cash.is_finite() || state.cash <= 0.0 {
            trades_skipped_capacity += 1;
            continue;
        }

        if trades_taken == 0 {
            state.equity_curve.push(EquityPoint {
                ts: trade.entry_ts,
                equity: initial_equity,
                drawdown_pct: 0.0,
                open_positions: 0,
            });
        }

        let alloc = compute_slot_allocation(state.cash, open.len(), max_concurrent);
        if alloc <= 0.0 {
            trades_skipped_capacity += 1;
            continue;
        }
        state.cash = (state.cash - alloc).max(0.0);
        open.push(OpenPos {
            exit_ts: trade.exit_ts,
            allocated: alloc,
            net_return_frac,
        });
        if open.len() > peak_concurrent {
            peak_concurrent = open.len();
        }
        trades_taken += 1;
        net_ret_pct_sum += net_return_frac * 100.0;
    }

    // Settle all remaining open positions in ascending exit_ts order.
    open.sort_by_key(|p| p.exit_ts);
    let final_open = open;
    for idx in 0..final_open.len() {
        let pos = final_open[idx];
        let remaining = &final_open[idx + 1..];
        state.settle_position(pos, remaining);
    }

    let final_equity = state.cash;
    let total_return_pct = ((final_equity - initial_equity) / initial_equity) * 100.0;
    let net_profit_factor = (state.gross_loss_dollars > 0.0)
        .then_some(state.gross_win_dollars / state.gross_loss_dollars);
    let avg_net_trade_return_pct =
        (trades_taken > 0).then_some(net_ret_pct_sum / (trades_taken as f64));

    PaperPortfolioSummary {
        initial_equity,
        final_equity,
        total_return_pct,
        max_drawdown_pct: state.max_drawdown_pct,
        trades_taken,
        trades_skipped_capacity,
        peak_concurrent,
        max_concurrent_positions: max_concurrent,
        round_trip_cost_bps,
        net_profit_factor,
        avg_net_trade_return_pct,
        equity_curve: state.equity_curve,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_trades_returns_unchanged_equity() {
        let summary = simulate_paper_portfolio(&[], PaperPortfolioConfig::default());
        assert_eq!(summary.initial_equity, 10_000.0);
        assert_eq!(summary.final_equity, 10_000.0);
        assert_eq!(summary.total_return_pct, 0.0);
        assert_eq!(summary.max_drawdown_pct, 0.0);
        assert_eq!(summary.trades_taken, 0);
        assert_eq!(summary.trades_skipped_capacity, 0);
        assert_eq!(summary.peak_concurrent, 0);
        assert_eq!(summary.net_profit_factor, None);
        assert_eq!(summary.avg_net_trade_return_pct, None);
        assert!(summary.equity_curve.is_empty());
    }

    #[test]
    fn single_trade_applies_slippage_and_slot_sizing() {
        let trades = [PaperTrade {
            id: 1,
            entry_ts: 1000,
            exit_ts: 2000,
            realized_return_pct: 4.10, // net 4.00% after 10 bps
        }];
        let summary = simulate_paper_portfolio(&trades, PaperPortfolioConfig::default());
        // Allocates 1/4 of $10,000 = $2,500; gains 4% = $100
        assert!((summary.final_equity - 10_100.0).abs() < 1e-6);
        assert!((summary.total_return_pct - 1.0).abs() < 1e-6);
        assert_eq!(summary.trades_taken, 1);
        assert_eq!(summary.peak_concurrent, 1);
        assert!((summary.avg_net_trade_return_pct.unwrap() - 4.0).abs() < 1e-6);
        assert_eq!(summary.net_profit_factor, None);
        assert_eq!(summary.equity_curve.len(), 2);
        assert_eq!(summary.equity_curve[0].ts, 1000);
        assert_eq!(summary.equity_curve[0].equity, 10_000.0);
        assert_eq!(summary.equity_curve[1].ts, 2000);
        assert!((summary.equity_curve[1].equity - 10_100.0).abs() < 1e-6);
    }

    #[test]
    fn four_simultaneous_trades_split_equally_and_fifth_is_skipped() {
        let trades = [
            PaperTrade {
                id: 1,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 2.0,
            },
            PaperTrade {
                id: 2,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 2.0,
            },
            PaperTrade {
                id: 3,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 2.0,
            },
            PaperTrade {
                id: 4,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 2.0,
            },
            PaperTrade {
                id: 5,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 10.0,
            },
            // Enters after batch closes -> compounds
            PaperTrade {
                id: 6,
                entry_ts: 200,
                exit_ts: 300,
                realized_return_pct: 4.0,
            },
        ];
        let cfg = PaperPortfolioConfig {
            initial_equity: 10_000.0,
            max_concurrent_positions: 4,
            round_trip_cost_bps: 0.0,
        };
        let summary = simulate_paper_portfolio(&trades, cfg);
        assert_eq!(summary.trades_taken, 5);
        assert_eq!(summary.trades_skipped_capacity, 1);
        assert_eq!(summary.peak_concurrent, 4);
        // After batch 1: 4 x $2,500 at +2% = $10,200. Trade 6: $2,550 at +4% = +$102 -> $10,302.
        assert!((summary.final_equity - 10_302.0).abs() < 1e-6);
    }

    #[test]
    fn tracks_drawdown_recovery_and_net_profit_factor() {
        let trades = [
            PaperTrade {
                id: 1,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: 4.0, // $2,500 -> +$100 => $10,100
            },
            PaperTrade {
                id: 2,
                entry_ts: 200,
                exit_ts: 300,
                realized_return_pct: -8.0, // $2,525 -> -$202 => $9,898 (dd from 10,100 = 2.0%)
            },
            PaperTrade {
                id: 3,
                entry_ts: 300,
                exit_ts: 400,
                realized_return_pct: 12.0, // $2,474.5 -> +$296.94 => $10,194.94
            },
        ];
        let cfg = PaperPortfolioConfig {
            initial_equity: 10_000.0,
            max_concurrent_positions: 4,
            round_trip_cost_bps: 0.0,
        };
        let summary = simulate_paper_portfolio(&trades, cfg);
        assert!((summary.max_drawdown_pct - 2.0).abs() < 1e-6);
        assert!(summary.final_equity > 10_190.0);
        let expected_pf = (100.0 + 296.94) / 202.0;
        assert!((summary.net_profit_factor.unwrap() - expected_pf).abs() < 1e-3);
    }

    #[test]
    fn filters_non_finite_trades_and_clamps_total_loss() {
        let trades = [
            PaperTrade {
                id: 1,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: f64::NAN,
            },
            PaperTrade {
                id: 2,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: f64::INFINITY,
            },
            PaperTrade {
                id: 3,
                entry_ts: 100,
                exit_ts: 200,
                realized_return_pct: -150.0,
            },
        ];
        let cfg = PaperPortfolioConfig {
            initial_equity: 10_000.0,
            max_concurrent_positions: 4,
            round_trip_cost_bps: 10.0,
        };
        let summary = simulate_paper_portfolio(&trades, cfg);
        assert_eq!(summary.trades_taken, 1);
        // Slot of $2,500 loses 100% max -> $7,500 remaining
        assert!((summary.final_equity - 7_500.0).abs() < 1e-6);
        assert!((summary.max_drawdown_pct - 25.0).abs() < 1e-6);
    }

    #[test]
    fn capacity_tie_breaking_is_causal_and_ignores_exit_ts() {
        let cfg = PaperPortfolioConfig {
            initial_equity: 10_000.0,
            max_concurrent_positions: 1,
            round_trip_cost_bps: 0.0,
        };
        let early_exit_winner = [
            PaperTrade {
                id: 1,
                entry_ts: 100,
                exit_ts: 500,
                realized_return_pct: -10.0,
            },
            PaperTrade {
                id: 2,
                entry_ts: 100,
                exit_ts: 150,
                realized_return_pct: 20.0,
            },
        ];
        let swapped_exit = [
            PaperTrade {
                id: 1,
                entry_ts: 100,
                exit_ts: 150,
                realized_return_pct: -10.0,
            },
            PaperTrade {
                id: 2,
                entry_ts: 100,
                exit_ts: 500,
                realized_return_pct: 20.0,
            },
        ];
        let s1 = simulate_paper_portfolio(&early_exit_winner, cfg);
        let s2 = simulate_paper_portfolio(&swapped_exit, cfg);
        // Deterministic by (entry_ts, id): trade 1 is always chosen regardless of exit_ts.
        assert_eq!(s1.trades_taken, 1);
        assert_eq!(s2.trades_taken, 1);
        assert!((s1.final_equity - 9_000.0).abs() < 1e-6);
        assert!((s2.final_equity - 9_000.0).abs() < 1e-6);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn verify_net_trade_return_fraction_bounds() {
        let ret_f32: f32 = kani::any();
        let cost_f32: f32 = kani::any();
        let ret = f64::from(ret_f32);
        let cost = f64::from(cost_f32);

        let res = net_trade_return_fraction(ret, cost);
        if !ret.is_finite() || !cost.is_finite() || cost < 0.0 {
            assert!(res.is_none());
        } else if let Some(frac) = res {
            assert!(frac.is_finite());
            assert!(frac >= -1.0);
        }
    }

    #[kani::proof]
    fn verify_compute_slot_allocation_bounds() {
        let cash_f32: f32 = kani::any();
        let open_count: u8 = kani::any();
        let max_concurrent: u8 = kani::any();
        let cash = f64::from(cash_f32);

        let alloc =
            compute_slot_allocation(cash, usize::from(open_count), usize::from(max_concurrent));
        assert!(alloc.is_finite());
        assert!(alloc >= 0.0);
        if cash.is_finite() && cash > 0.0 {
            assert!(alloc <= cash);
        }
        if max_concurrent == 0 || open_count >= max_concurrent || !cash.is_finite() || cash <= 0.0 {
            assert_eq!(alloc, 0.0);
        }
    }

    #[kani::proof]
    fn verify_compute_drawdown_pct_bounds() {
        let peak_f32: f32 = kani::any();
        let curr_f32: f32 = kani::any();
        let peak = f64::from(peak_f32);
        let curr = f64::from(curr_f32);

        let dd = compute_drawdown_pct(peak, curr);
        assert!(dd.is_finite());
        assert!(dd >= 0.0 && dd <= 100.0);
        if peak.is_finite() && curr.is_finite() && peak > 0.0 && curr >= peak {
            assert_eq!(dd, 0.0);
        }
        if peak.is_finite() && curr.is_finite() && peak > 0.0 && curr <= 0.0 {
            assert_eq!(dd, 100.0);
        }
    }
}

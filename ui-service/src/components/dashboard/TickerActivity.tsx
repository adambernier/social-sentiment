import React, { useMemo, useState } from "react";
import { LayoutGrid, Table2, Zap } from "lucide-react";
import { cn } from "./utils";
import type { LeaderboardEntry } from "../types";
import type { DashboardDataProps } from "../hooks/useDashboardData";

type SortMode = "score" | "iv_edge" | "buzz" | "sentiment" | "volume";
type ViewMode = "cards" | "matrix";

const SORT_OPTIONS: { key: SortMode; label: string }[] = [
  { key: "score", label: "Score" },
  { key: "iv_edge", label: "IV Edge" },
  { key: "buzz", label: "Buzz" },
  { key: "sentiment", label: "Sentiment" },
  { key: "volume", label: "Volume" },
];

function scoreBadgeClass(score: number): string {
  if (score >= 50) return "bg-emerald-500/20 text-emerald-300 border-emerald-500/30";
  if (score >= 30) return "bg-amber-500/15 text-amber-300 border-amber-500/30";
  return "bg-slate-800/80 text-slate-400 border-white/10";
}

function volTextClass(regime?: LeaderboardEntry["vol_regime"]): string {
  if (regime === "extreme") return "text-rose-300";
  if (regime === "elevated") return "text-amber-300";
  if (regime === "low") return "text-sky-300";
  return "text-slate-200";
}

function ivEdgePillClass(edge?: LeaderboardEntry["vol_pricing_edge"]): string {
  if (edge === "cheap_iv") return "bg-emerald-500/15 text-emerald-300 border-emerald-500/30";
  if (edge === "rich_iv") return "bg-amber-500/15 text-amber-300 border-amber-500/30";
  return "bg-slate-700/40 text-slate-300 border-white/10";
}

function formatTooltip(item: LeaderboardEntry): string {
  const parts: string[] = [];
  if (typeof item.setup_score === "number") {
    parts.push(`Setup ${Math.round(item.setup_score)}% (${item.setup_classification ?? "—"})`);
  }
  parts.push(
    `${item.post_count_4h} posts in 4h` +
      (item.buzz_z !== null
        ? ` (${item.buzz_z >= 0 ? "+" : ""}${item.buzz_z.toFixed(1)}σ vs baseline, n=${item.baseline_samples}h)`
        : "")
  );
  if (
    typeof item.sentiment_ci_low_4h === "number" &&
    typeof item.sentiment_ci_high_4h === "number"
  ) {
    const fmt = (v: number) => `${v > 0 ? "+" : ""}${Math.round(v * 100)}%`;
    const method =
      item.sentiment_bound_method_4h === "empirical_bernstein"
        ? "Empirical Bernstein"
        : "Hoeffding";
    parts.push(
      `95% CI [${fmt(item.sentiment_ci_low_4h)}, ${fmt(item.sentiment_ci_high_4h)}] (${method}, ${
        item.sentiment_significant_4h ? "sig" : "noise"
      })`
    );
  }
  if (typeof item.trailing_lead_r === "number") {
    const rounded = Math.abs(item.trailing_lead_r) < 0.005 ? 0 : item.trailing_lead_r;
    parts.push(`28d lead r = ${rounded > 0 ? "+" : ""}${rounded.toFixed(2)}`);
  }
  if (typeof item.expected_6h_range_pct === "number") {
    let volStr = `Pred 6h: ${item.expected_6h_range_pct.toFixed(1)}%`;
    if (
      typeof item.expected_6h_range_low_pct === "number" &&
      typeof item.expected_6h_range_high_pct === "number"
    ) {
      volStr += ` [${item.expected_6h_range_low_pct.toFixed(1)}–${item.expected_6h_range_high_pct.toFixed(1)}%]`;
    }
    if (typeof item.implied_6h_range_pct === "number") {
      volStr += ` vs Implied ${item.implied_6h_range_pct.toFixed(1)}%`;
      if (typeof item.atm_iv_pct === "number") {
        volStr += ` (IV ${Math.round(item.atm_iv_pct)}%)`;
      }
      if (typeof item.vol_edge_ratio === "number") {
        volStr += ` · ${item.vol_edge_ratio.toFixed(2)}×`;
      }
    }
    parts.push(volStr);
  }
  if (typeof item.days_to_earnings === "number") {
    parts.push(`Earnings in ${item.days_to_earnings}d`);
  }
  return parts.join(" · ");
}

function getCardPriorityBadge(item: LeaderboardEntry): { label: string; cls: string } | null {
  if (item.vol_pricing_edge === "cheap_iv") {
    return {
      label: "IV CHEAP",
      cls: "bg-emerald-500/15 text-emerald-300 border-emerald-500/30",
    };
  }
  if (item.vol_pricing_edge === "rich_iv") {
    return {
      label: "IV RICH",
      cls: "bg-amber-500/15 text-amber-300 border-amber-500/30",
    };
  }
  if (typeof item.days_to_earnings === "number" && item.days_to_earnings >= 0 && item.days_to_earnings <= 7) {
    return {
      label: `E ${item.days_to_earnings}d`,
      cls: "bg-amber-500/15 text-amber-300 border-amber-500/30",
    };
  }
  if (item.has_recent_insider_buy) {
    return {
      label: "Form 4",
      cls: "bg-emerald-500/15 text-emerald-300 border-emerald-500/30",
    };
  }
  if (item.has_recent_8k) {
    return {
      label: "8-K",
      cls: "bg-violet-500/15 text-violet-300 border-violet-500/30",
    };
  }
  if (item.sentiment_significant_4h) {
    return {
      label: "sig",
      cls:
        item.sentiment_index_4h >= 0
          ? "bg-emerald-500/15 text-emerald-300 border-emerald-500/30"
          : "bg-rose-500/15 text-rose-300 border-rose-500/30",
    };
  }
  return null;
}

export default function TickerActivity({ state, setters }: DashboardDataProps) {
  const { leaderboard, symbol } = state;
  const { setSymbol } = setters;
  const [sortMode, setSortMode] = useState<SortMode>("score");
  const [viewMode, setViewMode] = useState<ViewMode>("cards");

  const sortedLeaderboard = useMemo(() => {
    if (!leaderboard) return [];
    const copy = [...leaderboard];
    const byBuzz = (a: LeaderboardEntry, b: LeaderboardEntry) =>
      (b.buzz_z ?? -999) - (a.buzz_z ?? -999);

    if (sortMode === "score") {
      return copy.sort((a, b) => {
        const diff = (b.setup_score ?? -1) - (a.setup_score ?? -1);
        return diff !== 0 ? diff : byBuzz(a, b);
      });
    }
    if (sortMode === "iv_edge") {
      return copy.sort((a, b) => {
        const aHas = typeof a.vol_edge_ratio === "number";
        const bHas = typeof b.vol_edge_ratio === "number";
        if (aHas && bHas) {
          return Math.abs((b.vol_edge_ratio as number) - 1) - Math.abs((a.vol_edge_ratio as number) - 1);
        }
        if (aHas) return -1;
        if (bHas) return 1;
        return byBuzz(a, b);
      });
    }
    if (sortMode === "sentiment") {
      return copy.sort((a, b) => b.sentiment_index_4h - a.sentiment_index_4h);
    }
    if (sortMode === "volume") {
      return copy.sort((a, b) => b.post_count_4h - a.post_count_4h);
    }
    return copy.sort(byBuzz);
  }, [leaderboard, sortMode]);

  if (!leaderboard || leaderboard.length === 0) return null;

  return (
    <section className="bg-slate-900/40 backdrop-blur-xl border border-white/5 rounded-2xl p-4 shadow-2xl">
      <div className="flex flex-wrap items-center justify-between gap-2 mb-3">
        <h3 className="text-sm font-semibold text-slate-300 flex items-center gap-2">
          <Zap className="w-4 h-4 text-amber-400 shrink-0" /> Watchlist Radar
          <span className="text-[10px] font-normal text-slate-500 normal-case hidden sm:inline">
            Setup score · 6h vol vs IV · 4h buzz
          </span>
        </h3>
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex items-center gap-0.5 bg-slate-950/60 p-0.5 rounded-lg border border-white/5 text-[10px]">
            {SORT_OPTIONS.map((opt) => (
              <button
                key={opt.key}
                type="button"
                onClick={() => setSortMode(opt.key)}
                className={cn(
                  "px-2 py-0.5 rounded-md font-semibold transition-colors cursor-pointer",
                  sortMode === opt.key
                    ? "bg-indigo-500/25 text-indigo-300 border border-indigo-500/30"
                    : "text-slate-400 hover:text-slate-200 border border-transparent"
                )}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <div className="flex items-center gap-0.5 bg-slate-950/60 p-0.5 rounded-lg border border-white/5 text-[10px]">
            <button
              type="button"
              onClick={() => setViewMode("cards")}
              className={cn(
                "flex items-center gap-1 px-2 py-0.5 rounded-md font-semibold transition-colors cursor-pointer",
                viewMode === "cards"
                  ? "bg-slate-800 text-white border border-white/10"
                  : "text-slate-400 hover:text-slate-200 border border-transparent"
              )}
              title="Compact ticker cards"
            >
              <LayoutGrid className="w-3 h-3" />
              Cards
            </button>
            <button
              type="button"
              onClick={() => setViewMode("matrix")}
              className={cn(
                "flex items-center gap-1 px-2 py-0.5 rounded-md font-semibold transition-colors cursor-pointer",
                viewMode === "matrix"
                  ? "bg-slate-800 text-white border border-white/10"
                  : "text-slate-400 hover:text-slate-200 border border-transparent"
              )}
              title="Full sortable opportunity & IV matrix"
            >
              <Table2 className="w-3 h-3" />
              Matrix
            </button>
          </div>
        </div>
      </div>

      {viewMode === "cards" ? (
        <div className="flex gap-2 overflow-x-auto pb-1.5 custom-scrollbar">
          {sortedLeaderboard.map((item) => {
            const active = symbol === item.symbol;
            const si = item.sentiment_index_4h;
            const z = item.buzz_z;
            const hasScore = typeof item.setup_score === "number";
            const status =
              z !== null && z >= 2 && item.post_count_4h >= 10
                ? { label: "Buzzing", cls: "bg-amber-500/20 text-amber-300 border-amber-500/25" }
                : z !== null && z >= 1 && item.post_count_4h >= 5
                  ? { label: "Active", cls: "bg-emerald-500/10 text-emerald-400 border-emerald-500/20" }
                  : null;
            const footerBadge = getCardPriorityBadge(item);

            return (
              <button
                key={item.symbol}
                type="button"
                onClick={() => setSymbol(item.symbol)}
                title={formatTooltip(item)}
                className={cn(
                  "flex-shrink-0 min-w-[138px] flex flex-col gap-1 p-2.5 rounded-xl border text-left transition-all cursor-pointer",
                  active
                    ? "bg-indigo-500/20 border-indigo-500/50 shadow-[0_0_12px_rgba(99,102,241,0.18)]"
                    : "bg-slate-950/50 border-white/5 hover:bg-slate-800/60 hover:border-white/10"
                )}
              >
                <div className="flex items-center justify-between w-full min-h-[18px] gap-1.5">
                  <span className="font-bold text-white text-sm">{item.symbol}</span>
                  {hasScore && (item.setup_score as number) > 0 ? (
                    <span
                      className={cn(
                        "text-[9px] font-bold px-1.5 py-0.5 rounded border tabular-nums",
                        scoreBadgeClass(item.setup_score as number)
                      )}
                    >
                      {Math.round(item.setup_score as number)}%
                    </span>
                  ) : status ? (
                    <span className={cn("text-[9px] font-semibold px-1.5 py-0.5 rounded border", status.cls)}>
                      {status.label}
                    </span>
                  ) : null}
                </div>
                <div className="flex items-center justify-between w-full tabular-nums">
                  <span className="text-[10px] text-slate-400">{item.post_count_4h} posts</span>
                  <span
                    className={cn(
                      "text-[10px] font-semibold",
                      si > 0.1
                        ? item.sentiment_significant_4h ? "text-emerald-400" : "text-emerald-400/70"
                        : si < -0.1
                          ? item.sentiment_significant_4h ? "text-rose-400" : "text-rose-400/70"
                          : "text-slate-400"
                    )}
                  >
                    {si > 0 ? "+" : ""}{(si * 100).toFixed(0)}%
                  </span>
                </div>
                <div className="flex items-center justify-between w-full gap-1.5 pt-0.5 border-t border-white/5 tabular-nums min-h-[18px]">
                  <span className={cn("text-[9px] font-semibold", volTextClass(item.vol_regime))}>
                    {typeof item.expected_6h_range_pct === "number"
                      ? `6h ${item.expected_6h_range_pct.toFixed(1)}%`
                      : "6h —"}
                  </span>
                  {footerBadge && (
                    <span
                      className={cn(
                        "text-[9px] font-bold px-1 rounded border uppercase tracking-wide",
                        footerBadge.cls
                      )}
                    >
                      {footerBadge.label}
                    </span>
                  )}
                </div>
              </button>
            );
          })}
        </div>
      ) : (
        <div className="overflow-x-auto custom-scrollbar">
          <table className="w-full text-left text-xs tabular-nums border-collapse min-w-[760px]">
            <thead>
              <tr className="text-[10px] font-bold uppercase tracking-wider text-slate-500 border-b border-white/5">
                <th className="py-2 pr-3">Ticker</th>
                <th
                  className="py-2 px-2 cursor-pointer hover:text-slate-300"
                  onClick={() => setSortMode("score")}
                >
                  Score
                </th>
                <th
                  className="py-2 px-2 cursor-pointer hover:text-slate-300"
                  onClick={() => setSortMode("buzz")}
                >
                  4h Buzz &amp; Sent
                </th>
                <th className="py-2 px-2">28d Lead r</th>
                <th className="py-2 px-2">Pred 6h</th>
                <th className="py-2 px-2">Implied 6h (IV)</th>
                <th
                  className="py-2 px-2 cursor-pointer hover:text-slate-300"
                  onClick={() => setSortMode("iv_edge")}
                >
                  IV Edge
                </th>
                <th className="py-2 px-2">P/C</th>
                <th className="py-2 pl-2 text-right">Earnings</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-white/[0.04]">
              {sortedLeaderboard.map((item) => {
                const active = symbol === item.symbol;
                const score = typeof item.setup_score === "number" ? item.setup_score : null;
                const si = item.sentiment_index_4h;
                const z = item.buzz_z;
                const leadR = item.trailing_lead_r;

                return (
                  <tr
                    key={item.symbol}
                    onClick={() => setSymbol(item.symbol)}
                    title={formatTooltip(item)}
                    className={cn(
                      "cursor-pointer transition-colors",
                      active
                        ? "bg-indigo-500/15 hover:bg-indigo-500/20"
                        : "hover:bg-white/[0.04]"
                    )}
                  >
                    <td className="py-2 pr-3">
                      <div className="flex items-center gap-1.5">
                        <span className="font-bold text-white">{item.symbol}</span>
                        {item.has_recent_insider_buy && (
                          <span className="text-[9px] font-bold px-1 rounded bg-emerald-500/15 text-emerald-300 border border-emerald-500/30">
                            Buy
                          </span>
                        )}
                        {item.has_recent_8k && (
                          <span className="text-[9px] font-bold px-1 rounded bg-violet-500/15 text-violet-300 border border-violet-500/30">
                            8-K
                          </span>
                        )}
                      </div>
                    </td>
                    <td className="py-2 px-2">
                      {score != null ? (
                        <div className="flex items-center gap-2">
                          <span className={cn("font-bold min-w-[30px]", score >= 50 ? "text-emerald-300" : score >= 30 ? "text-amber-300" : "text-slate-400")}>
                            {Math.round(score)}%
                          </span>
                          <div className="w-12 h-1.5 bg-slate-800 rounded-full overflow-hidden">
                            <div
                              className={cn(
                                "h-full rounded-full",
                                score >= 50 ? "bg-emerald-400" : score >= 30 ? "bg-amber-400" : "bg-slate-500"
                              )}
                              style={{ width: `${Math.min(100, Math.max(0, score))}%` }}
                            />
                          </div>
                        </div>
                      ) : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                    <td className="py-2 px-2">
                      <div className="flex items-center gap-2">
                        <span className="text-slate-300">{item.post_count_4h}</span>
                        <span
                          className={cn(
                            "font-semibold",
                            si > 0.1 ? "text-emerald-400" : si < -0.1 ? "text-rose-400" : "text-slate-400"
                          )}
                        >
                          {si > 0 ? "+" : ""}{(si * 100).toFixed(0)}%
                        </span>
                        {z !== null && z >= 2 && item.post_count_4h >= 10 && (
                          <span className="text-[9px] font-semibold px-1 rounded bg-amber-500/20 text-amber-300">
                            Buzzing
                          </span>
                        )}
                        {z !== null && z >= 1 && z < 2 && item.post_count_4h >= 5 && (
                          <span className="text-[9px] font-semibold px-1 rounded bg-emerald-500/10 text-emerald-400">
                            Active
                          </span>
                        )}
                      </div>
                    </td>
                    <td className="py-2 px-2">
                      {typeof leadR === "number" ? (() => {
                        const rounded = Math.abs(leadR) < 0.005 ? 0 : leadR;
                        return (
                          <span
                            className={cn(
                              "font-semibold",
                              rounded >= 0.1 ? "text-emerald-400" : rounded < 0 ? "text-rose-400/80" : "text-slate-400"
                            )}
                          >
                            {rounded > 0 ? "+" : ""}{rounded.toFixed(2)}
                          </span>
                        );
                      })() : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                    <td className="py-2 px-2">
                      {typeof item.expected_6h_range_pct === "number" ? (
                        <span className={cn("font-semibold", volTextClass(item.vol_regime))}>
                          {item.expected_6h_range_pct.toFixed(1)}%
                        </span>
                      ) : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                    <td className="py-2 px-2 text-slate-300">
                      {typeof item.implied_6h_range_pct === "number" ? (
                        <>
                          {item.implied_6h_range_pct.toFixed(1)}%
                          {typeof item.atm_iv_pct === "number" && (
                            <span className="text-slate-500 ml-1">({Math.round(item.atm_iv_pct)}%)</span>
                          )}
                        </>
                      ) : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                    <td className="py-2 px-2">
                      {item.vol_pricing_edge_label ? (
                        <div className="flex items-center gap-1.5">
                          <span
                            className={cn(
                              "text-[9px] font-bold px-1.5 py-0.5 rounded border uppercase tracking-wide",
                              ivEdgePillClass(item.vol_pricing_edge)
                            )}
                          >
                            {item.vol_pricing_edge_label}
                          </span>
                          {typeof item.vol_edge_ratio === "number" && (
                            <span className="text-[10px] text-slate-400">
                              {item.vol_edge_ratio.toFixed(2)}×
                            </span>
                          )}
                        </div>
                      ) : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                    <td className="py-2 px-2 text-slate-300">
                      {typeof item.put_call_volume_ratio === "number"
                        ? item.put_call_volume_ratio.toFixed(2)
                        : <span className="text-slate-500">—</span>}
                    </td>
                    <td className="py-2 pl-2 text-right">
                      {typeof item.days_to_earnings === "number" ? (
                        <span
                          className={cn(
                            "font-semibold",
                            item.days_to_earnings <= 7 ? "text-amber-300" : "text-slate-400"
                          )}
                        >
                          {item.days_to_earnings}d
                        </span>
                      ) : (
                        <span className="text-slate-500">—</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}

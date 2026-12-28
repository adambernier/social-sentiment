import React from "react";
import { TrendingUp, TrendingDown, Zap, BarChart3 } from "lucide-react";
import { cn, formatLargeNumber } from "./utils";
import type { DashboardDataProps } from "../hooks/useDashboardData";

const InfoTooltip = ({ text }: { text: string }) => (
  <div className="group relative ml-1.5 flex items-center justify-center">
    <button
      type="button"
      tabIndex={0}
      aria-label={text}
      className="w-3.5 h-3.5 rounded-full bg-white/10 text-[9px] flex items-center justify-center text-slate-400 cursor-help hover:bg-white/20 hover:text-white focus:outline-none focus:ring-1 focus:ring-indigo-400 transition-colors"
    >
      ?
    </button>
    <div className="pointer-events-none absolute bottom-full left-1/2 -translate-x-1/2 mb-2 w-44 sm:w-48 opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100 bg-slate-900 text-slate-200 text-xs rounded-lg p-2.5 border border-slate-700 shadow-xl z-50 text-center font-normal tracking-normal leading-relaxed">
      {text}
      <div className="absolute top-full left-1/2 -translate-x-1/2 border-4 border-transparent border-t-slate-900"></div>
    </div>
  </div>
);

export default function TelemetryGrid({ state, computed }: DashboardDataProps) {
  const { symbol, latestQuote, primaryDelta, futureSymbol, futureQuote, futureDelta, metrics } = state;
  const {
    totalMentions,
    bullishCount,
    bearishCount,
    neutralCount,
    bullishPct,
    bearishPct,
    neutralPct,
    vixRegime,
  } = computed;

  const peText = metrics?.pe_ratio != null ? metrics.pe_ratio.toFixed(1) : "---";
  const betaText = metrics?.beta != null ? metrics.beta.toFixed(2) : "---";
  const ret1yText =
    metrics?.avg_return_1y != null
      ? `${metrics.avg_return_1y >= 0 ? "+" : ""}${(metrics.avg_return_1y * 100).toFixed(0)}%`
      : "---";
  const metricsTooltip = metrics?.updated_at
    ? `Trailing P/E, Beta, and 1Y return (updated ${new Intl.DateTimeFormat("en-US", {
        timeZone: "America/New_York",
        month: "short",
        day: "numeric",
        hour: "numeric",
        minute: "2-digit",
        hour12: true,
      }).format(new Date(metrics.updated_at))} ET).`
    : "Trailing P/E, Beta, and 1Y annual return for the selected symbol.";

  return (
    <div className="grid grid-cols-2 md:grid-cols-3 xl:grid-cols-6 gap-4 w-full">
      {/* 1. Price + Live Volume */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-blue-500/20 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors flex flex-col justify-between">
        <div className="flex items-center justify-between text-slate-400 mb-1">
          <span className="text-xs font-medium text-blue-400 flex items-center">
            {symbol} Price <InfoTooltip text="Current market price (delta since last regular close) and session cumulative volume." />
          </span>
        </div>
        <div className="flex items-end justify-between gap-1 tabular-nums">
          <div className="text-2xl font-bold text-white">${latestQuote?.price?.toFixed(2) || "---"}</div>
          {primaryDelta && (
            <div
              className={cn(
                "text-xs font-semibold px-1.5 py-0.5 rounded-md mb-0.5",
                primaryDelta.pct_change >= 0 ? "bg-emerald-500/20 text-emerald-400" : "bg-rose-500/20 text-rose-400"
              )}
            >
              {primaryDelta.pct_change >= 0 ? "↑" : "↓"} {Math.abs(primaryDelta.pct_change).toFixed(2)}%
            </div>
          )}
        </div>
        <div className="mt-1.5 text-[10px] text-slate-400 tabular-nums">
          Vol: <span className="text-slate-200 font-semibold">{formatLargeNumber(latestQuote?.volume)}</span>
        </div>
      </div>

      {/* 2. Bullish Sentiment */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-emerald-500/20 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors relative flex flex-col justify-between">
        <div className="absolute inset-0 overflow-hidden rounded-2xl pointer-events-none">
          <div className="absolute top-0 right-0 p-3 opacity-10">
            <TrendingUp className="w-10 h-10 text-emerald-500" />
          </div>
        </div>
        <div className="flex items-center gap-2 text-emerald-400 mb-1">
          <span className="text-xs font-medium flex items-center">
            Bullish <InfoTooltip text="Percentage of posts expressing positive/bullish sentiment over the selected window." />
          </span>
        </div>
        <div className="flex items-baseline justify-between gap-2 tabular-nums">
          <div className="text-2xl font-bold text-white">{bullishPct}%</div>
          <span className="text-[10px] text-slate-400">{formatLargeNumber(bullishCount)} · {neutralPct}% neu</span>
        </div>
        <div
          className="mt-2 h-1 w-full bg-slate-800 rounded-full overflow-hidden flex"
          title={`Bullish: ${bullishPct}% (${bullishCount}) · Neutral: ${neutralPct}% (${neutralCount}) · Bearish: ${bearishPct}% (${bearishCount})`}
        >
          <div className="bg-emerald-500 h-full transition-all duration-300" style={{ width: `${bullishPct}%` }} />
          <div className="bg-slate-500 h-full transition-all duration-300" style={{ width: `${neutralPct}%` }} />
          <div className="bg-rose-500/40 h-full transition-all duration-300" style={{ width: `${bearishPct}%` }} />
        </div>
      </div>

      {/* 3. Bearish Sentiment */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-rose-500/20 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors relative flex flex-col justify-between">
        <div className="absolute inset-0 overflow-hidden rounded-2xl pointer-events-none">
          <div className="absolute top-0 right-0 p-3 opacity-10">
            <TrendingDown className="w-10 h-10 text-rose-500" />
          </div>
        </div>
        <div className="flex items-center gap-2 text-rose-400 mb-1">
          <span className="text-xs font-medium flex items-center">
            Bearish <InfoTooltip text="Percentage of posts expressing negative/bearish sentiment over the selected window." />
          </span>
        </div>
        <div className="flex items-baseline justify-between gap-2 tabular-nums">
          <div className="text-2xl font-bold text-white">{bearishPct}%</div>
          <span className="text-[10px] text-slate-400">{formatLargeNumber(bearishCount)} / {formatLargeNumber(totalMentions)}</span>
        </div>
        <div
          className="mt-2 h-1 w-full bg-slate-800 rounded-full overflow-hidden flex"
          title={`Bearish: ${bearishPct}% (${bearishCount}) · Neutral: ${neutralPct}% (${neutralCount}) · Bullish: ${bullishPct}% (${bullishCount})`}
        >
          <div className="bg-rose-500 h-full transition-all duration-300" style={{ width: `${bearishPct}%` }} />
          <div className="bg-slate-500 h-full transition-all duration-300" style={{ width: `${neutralPct}%` }} />
          <div className="bg-emerald-500/40 h-full transition-all duration-300" style={{ width: `${bullishPct}%` }} />
        </div>
      </div>

      {/* 4. Primary Index Futures */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-blue-500/20 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors flex flex-col justify-between">
        <div className="flex flex-col text-slate-400 mb-1">
          <span className="text-xs font-medium text-blue-400 flex items-center">
            {futureSymbol || "NQ=F"} <InfoTooltip text="Primary benchmark equity index futures contract (since last regular close)." />
          </span>
        </div>
        <div className="flex items-end justify-between gap-1 tabular-nums">
          <div className="text-2xl font-bold text-white">
            {futureQuote?.price != null ? Math.round(futureQuote.price).toLocaleString() : "---"}
          </div>
          {futureDelta && (
            <div
              className={cn(
                "text-xs font-semibold px-1.5 py-0.5 rounded-md mb-0.5",
                futureDelta.pct_change >= 0 ? "bg-emerald-500/20 text-emerald-400" : "bg-rose-500/20 text-rose-400"
              )}
            >
              {futureDelta.pct_change >= 0 ? "↑" : "↓"} {Math.abs(futureDelta.pct_change).toFixed(2)}%
            </div>
          )}
        </div>
        <div className="mt-1.5 text-[10px] text-slate-500">Benchmark futures</div>
      </div>

      {/* 5. VIX Volatility Regime */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-blue-500/20 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors flex flex-col justify-between">
        <div className="flex items-center gap-1.5 text-blue-400 mb-1">
          <Zap className="w-3.5 h-3.5 shrink-0" />
          <span className="text-xs font-medium flex items-center">
            VIX Regime <InfoTooltip text="Market volatility regime. Low VIX (<18) applies a -10% chop penalty; elevated VIX favors mean-reversion." />
          </span>
        </div>
        <div className={cn("text-2xl font-bold tabular-nums", vixRegime.color)}>{vixRegime.label}</div>
        <div className="mt-1.5 text-[10px] text-slate-500">Market volatility</div>
      </div>

      {/* 6. Compact Fundamentals (P/E · Beta · 1Y Return) */}
      <div className="bg-slate-900/40 backdrop-blur-md border border-white/10 rounded-2xl p-4 hover:bg-slate-900/60 transition-colors flex flex-col justify-between">
        <div className="flex items-center gap-1.5 text-slate-300 mb-1.5">
          <BarChart3 className="w-3.5 h-3.5 text-indigo-400 shrink-0" />
          <span className="text-xs font-medium flex items-center">
            Fundamentals <InfoTooltip text={metricsTooltip} />
          </span>
        </div>
        <div className="grid grid-cols-3 gap-1.5 tabular-nums">
          <div>
            <div className="text-[9px] uppercase tracking-wider text-slate-500">P/E</div>
            <div className="text-sm font-bold text-white">{peText}</div>
          </div>
          <div>
            <div className="text-[9px] uppercase tracking-wider text-slate-500">Beta</div>
            <div className="text-sm font-bold text-white">{betaText}</div>
          </div>
          <div>
            <div className="text-[9px] uppercase tracking-wider text-slate-500">1Y</div>
            <div
              className={cn(
                "text-sm font-bold",
                metrics?.avg_return_1y == null
                  ? "text-slate-400"
                  : metrics.avg_return_1y >= 0
                    ? "text-emerald-400"
                    : "text-rose-400"
              )}
            >
              {ret1yText}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

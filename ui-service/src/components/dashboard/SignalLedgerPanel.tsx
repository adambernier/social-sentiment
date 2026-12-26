"use client";

import React, { useState } from "react";
import { format } from "date-fns";
import {
  Activity,
  Bell,
  BellOff,
  ChevronDown,
  ChevronRight,
  RefreshCw,
} from "lucide-react";
import {
  Area,
  AreaChart,
  ReferenceLine,
  ResponsiveContainer,
  Tooltip,
  YAxis,
} from "recharts";
import type { PaperPortfolioView, SignalLedgerEntry } from "../types";
import {
  useSignalLedger,
  type LedgerStatusFilter,
  type LedgerTierFilter,
} from "../hooks/useSignalLedger";
import { cn } from "./utils";

interface SignalLedgerPanelProps {
  selectedSymbol: string;
  onSelectSymbol: (symbol: string) => void;
}

function fmtSignedPct(value: number | null | undefined, digits = 2): string {
  if (value == null || !Number.isFinite(value)) return "—";
  const sign = value >= 0 ? "+" : "";
  return `${sign}${value.toFixed(digits)}%`;
}

function fmtRate(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  return `${(value * 100).toFixed(1)}%`;
}

function fmtAlertLabel(formatName: string, minTier: string): string {
  const channel =
    formatName === "discord_dm"
      ? "DISCORD DM"
      : formatName === "discord"
        ? "DISCORD"
        : formatName.toUpperCase();
  const tier = minTier === "high_conviction" ? "HC" : "ALL BUY";
  return `${channel} ON · ${tier}`;
}

export default function SignalLedgerPanel({
  selectedSymbol,
  onSelectSymbol,
}: SignalLedgerPanelProps) {
  const [scopeSelectedOnly, setScopeSelectedOnly] = useState(false);
  const [tierFilter, setTierFilter] = useState<LedgerTierFilter>("all");
  const [statusFilter, setStatusFilter] = useState<LedgerStatusFilter>("all");
  const [expandedId, setExpandedId] = useState<number | null>(null);

  const { data, status, error, retry } = useSignalLedger({
    symbolFilter: scopeSelectedOnly ? selectedSymbol : null,
    tierFilter,
    statusFilter,
    limit: 50,
  });

  const summary = data?.summary;
  const hc = data?.highConviction;
  const portfolio: PaperPortfolioView | undefined =
    tierFilter === "high_conviction"
      ? data?.highConvictionPortfolio
      : data?.paperPortfolio;
  const signals = data?.signals ?? [];
  const hasActiveFilters =
    scopeSelectedOnly || tierFilter !== "all" || statusFilter !== "all";

  return (
    <section className="bg-slate-900/40 backdrop-blur-xl border border-white/5 rounded-2xl p-6 shadow-2xl space-y-5">
      {/* Header & Live Status Badges */}
      <div className="flex flex-col lg:flex-row lg:items-center lg:justify-between gap-4">
        <div className="space-y-1">
          <div className="flex items-center gap-2.5 flex-wrap">
            <Activity className="w-4 h-4 text-emerald-400" />
            <h3 className="text-lg font-bold text-white">
              Forward Signal Ledger
            </h3>
            {data && (
              <>
                <span
                  className={cn(
                    "text-[10px] font-bold px-2 py-0.5 rounded border uppercase tracking-wider",
                    data.enabled
                      ? "bg-emerald-500/10 text-emerald-300 border-emerald-500/25"
                      : "bg-slate-800/80 text-slate-400 border-white/10",
                  )}
                >
                  {data.enabled ? "Ledger Live" : "Ledger Paused"}
                </span>
                <span
                  className={cn(
                    "text-[10px] font-bold px-2 py-0.5 rounded border uppercase tracking-wider inline-flex items-center gap-1",
                    data.alertsEnabled
                      ? "bg-indigo-500/15 text-indigo-300 border-indigo-400/30"
                      : "bg-slate-800/80 text-slate-400 border-white/10",
                  )}
                >
                  {data.alertsEnabled ? (
                    <>
                      <Bell className="w-3 h-3" />
                      {fmtAlertLabel(data.alertFormat, data.alertMinTier)}
                    </>
                  ) : (
                    <>
                      <BellOff className="w-3 h-3" />
                      Alerts Off
                    </>
                  )}
                </span>
              </>
            )}
          </div>
          <p className="text-xs text-slate-400">
            Closed-hour live v3 emissions with frozen telemetry &amp; automatic
            6h volatility-scaled triple-barrier settlement
          </p>
        </div>

        {/* Filter Pills */}
        <div className="flex items-center gap-2 flex-wrap">
          <div className="flex items-center bg-slate-950/60 border border-white/5 rounded-xl p-1 text-[11px] font-semibold">
            <button
              type="button"
              onClick={() => setScopeSelectedOnly(false)}
              className={cn(
                "px-2.5 py-1 rounded-lg transition-colors",
                !scopeSelectedOnly
                  ? "bg-indigo-500/20 text-indigo-200 border border-indigo-400/30"
                  : "text-slate-400 hover:text-slate-200",
              )}
            >
              All Tickers
            </button>
            <button
              type="button"
              onClick={() => setScopeSelectedOnly(true)}
              className={cn(
                "px-2.5 py-1 rounded-lg transition-colors",
                scopeSelectedOnly
                  ? "bg-indigo-500/20 text-indigo-200 border border-indigo-400/30"
                  : "text-slate-400 hover:text-slate-200",
              )}
            >
              {selectedSymbol}
            </button>
          </div>

          <div className="flex items-center bg-slate-950/60 border border-white/5 rounded-xl p-1 text-[11px] font-semibold">
            <button
              type="button"
              onClick={() => setTierFilter("all")}
              className={cn(
                "px-2.5 py-1 rounded-lg transition-colors",
                tierFilter === "all"
                  ? "bg-slate-700/70 text-white"
                  : "text-slate-400 hover:text-slate-200",
              )}
            >
              All Tiers
            </button>
            <button
              type="button"
              onClick={() => setTierFilter("high_conviction")}
              className={cn(
                "px-2.5 py-1 rounded-lg transition-colors",
                tierFilter === "high_conviction"
                  ? "bg-amber-500/20 text-amber-200 border border-amber-400/30"
                  : "text-slate-400 hover:text-slate-200",
              )}
            >
              ★ High Conviction
            </button>
          </div>

          <div className="flex items-center bg-slate-950/60 border border-white/5 rounded-xl p-1 text-[11px] font-semibold">
            {(["all", "pending", "good", "bad"] as const).map((st) => (
              <button
                key={st}
                type="button"
                onClick={() => setStatusFilter(st)}
                className={cn(
                  "px-2 py-1 rounded-lg capitalize transition-colors",
                  statusFilter === st
                    ? "bg-slate-700/70 text-white"
                    : "text-slate-400 hover:text-slate-200",
                )}
              >
                {st}
              </button>
            ))}
          </div>

          <button
            type="button"
            onClick={retry}
            title="Refresh signal ledger"
            className="p-2 rounded-xl bg-slate-950/60 border border-white/5 text-slate-400 hover:text-white hover:border-white/20 transition-colors"
          >
            <RefreshCw
              className={cn(
                "w-3.5 h-3.5",
                status === "loading" && "animate-spin",
              )}
            />
          </button>
        </div>
      </div>

      {/* Paper-Trade KPI Strip */}
      <div className="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <div className="bg-slate-950/50 border border-white/5 rounded-xl p-3.5">
          <div className="text-[10px] font-bold text-slate-500 uppercase tracking-wider">
            Live Hit Rate
          </div>
          <div className="mt-1 flex items-baseline gap-2 tabular-nums">
            <span className="text-xl font-black text-white">
              {fmtRate(summary?.hitRate)}
            </span>
            <span className="text-[11px] text-slate-400">
              {summary ? `${summary.good}/${summary.resolved}` : "0/0"}
            </span>
          </div>
          <div className="mt-1 text-[10px] text-slate-400 tabular-nums">
            {summary?.wilsonLow != null && summary?.wilsonHigh != null
              ? `95% CI ${fmtRate(summary.wilsonLow)}–${fmtRate(summary.wilsonHigh)}`
              : "Awaiting resolved signals"}
            {hc && hc.resolved > 0 && tierFilter === "all"
              ? ` · ★ ${fmtRate(hc.hitRate)}`
              : ""}
          </div>
        </div>

        <div className="bg-slate-950/50 border border-white/5 rounded-xl p-3.5">
          <div className="text-[10px] font-bold text-slate-500 uppercase tracking-wider">
            Avg Return (6h)
          </div>
          <div className="mt-1 flex items-baseline gap-2 tabular-nums">
            <span
              className={cn(
                "text-xl font-black",
                summary?.avgReturnPct == null
                  ? "text-slate-300"
                  : summary.avgReturnPct >= 0
                    ? "text-emerald-400"
                    : "text-rose-400",
              )}
            >
              {fmtSignedPct(summary?.avgReturnPct)}
            </span>
          </div>
          <div className="mt-1 text-[10px] text-slate-400 tabular-nums">
            vs Bench:{" "}
            <span className="text-slate-200 font-semibold">
              {fmtSignedPct(summary?.avgExcessNqPct)}
            </span>
            {hc && hc.resolved > 0 && tierFilter === "all"
              ? ` · ★ ${fmtSignedPct(hc.avgExcessNqPct)}`
              : ""}
          </div>
        </div>

        <div className="bg-slate-950/50 border border-white/5 rounded-xl p-3.5">
          <div className="text-[10px] font-bold text-slate-500 uppercase tracking-wider">
            Profit Factor
          </div>
          <div className="mt-1 text-xl font-black text-white tabular-nums">
            {summary?.profitFactor != null
              ? summary.profitFactor.toFixed(2)
              : "—"}
          </div>
          <div className="mt-1 text-[10px] text-slate-400 tabular-nums">
            {hc && hc.profitFactor != null && tierFilter === "all"
              ? `★ HC PF ${hc.profitFactor.toFixed(2)}`
              : "Gross win / gross loss"}
          </div>
        </div>

        <div className="bg-slate-950/50 border border-white/5 rounded-xl p-3.5">
          <div className="text-[10px] font-bold text-slate-500 uppercase tracking-wider">
            Open / Emitted
          </div>
          <div className="mt-1 flex items-baseline gap-2 tabular-nums">
            <span className="text-xl font-black text-indigo-300">
              {summary?.pending ?? 0}
            </span>
            <span className="text-xs text-slate-400">
              / {summary?.totalEmitted ?? 0} total
            </span>
          </div>
          <div className="mt-1 text-[10px] text-slate-400 tabular-nums">
            {summary
              ? `${summary.resolved} settled · ${summary.expired} expired`
              : "—"}
          </div>
        </div>
      </div>

      {/* Paper-Portfolio Simulation Summary */}
      {portfolio && (
        <div className="rounded-xl border border-white/5 bg-slate-950/50 p-4 flex flex-col xl:flex-row xl:items-center gap-4">
          <div className="flex-1 space-y-2.5">
            <div className="flex items-center gap-2 flex-wrap">
              <span className="text-[10px] font-bold text-slate-400 uppercase tracking-wider">
                Paper Portfolio
              </span>
              <span className="text-[10px] text-slate-500 tabular-nums">
                ${(portfolio.initialEquity / 1000).toFixed(0)}k · Max{" "}
                {portfolio.maxConcurrentPositions} Concurrent ·{" "}
                {portfolio.roundTripCostBps.toFixed(0)}bps Cost
                {tierFilter === "high_conviction" ? " · ★ HC Only" : ""}
              </span>
            </div>
            <div className="grid grid-cols-2 sm:grid-cols-4 gap-3 tabular-nums">
              <div>
                <div className="text-[9px] font-semibold text-slate-500 uppercase tracking-wider">
                  Final Equity
                </div>
                <div className="mt-0.5 flex items-baseline gap-1.5">
                  <span className="text-sm font-black text-white">
                    $
                    {portfolio.finalEquity.toLocaleString(undefined, {
                      minimumFractionDigits: 2,
                      maximumFractionDigits: 2,
                    })}
                  </span>
                  <span
                    className={cn(
                      "text-[11px] font-bold",
                      portfolio.totalReturnPct >= 0
                        ? "text-emerald-400"
                        : "text-rose-400",
                    )}
                  >
                    {fmtSignedPct(portfolio.totalReturnPct)}
                  </span>
                </div>
              </div>
              <div>
                <div className="text-[9px] font-semibold text-slate-500 uppercase tracking-wider">
                  Max Drawdown
                </div>
                <div
                  className={cn(
                    "mt-0.5 text-sm font-black",
                    portfolio.maxDrawdownPct > 0
                      ? "text-rose-400"
                      : "text-slate-300",
                  )}
                >
                  {portfolio.maxDrawdownPct > 0
                    ? `-${portfolio.maxDrawdownPct.toFixed(2)}%`
                    : "0.00%"}
                </div>
              </div>
              <div>
                <div className="text-[9px] font-semibold text-slate-500 uppercase tracking-wider">
                  Taken / Skipped
                </div>
                <div className="mt-0.5 text-sm font-bold text-slate-200">
                  {portfolio.tradesTaken}{" "}
                  <span className="text-slate-500 font-normal">
                    / {portfolio.tradesSkippedCapacity} cap
                  </span>
                  <span className="ml-1.5 text-[10px] text-slate-400 font-normal">
                    (peak {portfolio.peakConcurrent}/
                    {portfolio.maxConcurrentPositions})
                  </span>
                </div>
              </div>
              <div>
                <div className="text-[9px] font-semibold text-slate-500 uppercase tracking-wider">
                  Net PF / Avg Trade
                </div>
                <div className="mt-0.5 text-sm font-bold text-slate-200">
                  {portfolio.netProfitFactor != null
                    ? portfolio.netProfitFactor.toFixed(2)
                    : "—"}
                  <span className="ml-1.5 text-[11px] text-slate-400 font-semibold">
                    {fmtSignedPct(portfolio.avgNetTradeReturnPct)}
                  </span>
                </div>
              </div>
            </div>
          </div>

          <div className="xl:w-72 shrink-0">
            {portfolio.equityCurve.length >= 2 ? (
              <div className="h-[72px] w-full">
                <ResponsiveContainer width="100%" height="100%">
                  <AreaChart
                    data={portfolio.equityCurve}
                    margin={{ top: 4, right: 4, bottom: 2, left: 4 }}
                  >
                    <defs>
                      <linearGradient
                        id="paperEquityGrad"
                        x1="0"
                        y1="0"
                        x2="0"
                        y2="1"
                      >
                        <stop
                          offset="5%"
                          stopColor={
                            portfolio.totalReturnPct >= 0
                              ? "#10b981"
                              : "#f43f5e"
                          }
                          stopOpacity={0.35}
                        />
                        <stop
                          offset="95%"
                          stopColor={
                            portfolio.totalReturnPct >= 0
                              ? "#10b981"
                              : "#f43f5e"
                          }
                          stopOpacity={0.0}
                        />
                      </linearGradient>
                    </defs>
                    <YAxis domain={["auto", "auto"]} hide />
                    <ReferenceLine
                      y={portfolio.initialEquity}
                      stroke="#475569"
                      strokeDasharray="3 3"
                    />
                    <Tooltip
                      contentStyle={{
                        backgroundColor: "#0f172a",
                        border: "1px solid rgba(255,255,255,0.1)",
                        borderRadius: "0.5rem",
                        fontSize: "11px",
                        color: "#e2e8f0",
                      }}
                      labelFormatter={(label) => {
                        try {
                          return format(new Date(String(label)), "MMM d, h:mm a");
                        } catch {
                          return String(label);
                        }
                      }}
                      formatter={(val) => {
                        const n = Number(val);
                        return [
                          Number.isFinite(n) ? `$${n.toFixed(2)}` : "—",
                          "Equity",
                        ];
                      }}
                    />
                    <Area
                      type="monotone"
                      dataKey="equity"
                      stroke={
                        portfolio.totalReturnPct >= 0 ? "#10b981" : "#f43f5e"
                      }
                      strokeWidth={1.75}
                      fill="url(#paperEquityGrad)"
                      isAnimationActive={false}
                    />
                  </AreaChart>
                </ResponsiveContainer>
              </div>
            ) : (
              <div className="h-[72px] rounded-lg border border-dashed border-white/10 flex items-center justify-center text-[11px] text-slate-500 px-3 text-center">
                Equity curve appears after settled trades resolve
              </div>
            )}
          </div>
        </div>
      )}

      {/* Error Banner */}
      {error && (
        <div className="rounded-xl border border-rose-500/30 bg-rose-500/10 px-4 py-2.5 text-xs text-rose-200 flex items-center justify-between gap-3">
          <span>{error}</span>
          <button
            type="button"
            onClick={retry}
            className="text-rose-100 font-semibold underline hover:no-underline shrink-0"
          >
            Retry
          </button>
        </div>
      )}

      {/* Signals Table */}
      {status === "loading" && !data ? (
        <div className="text-xs text-slate-500 py-8 text-center">
          Loading forward signal ledger...
        </div>
      ) : signals.length === 0 ? (
        <div className="rounded-xl border border-white/5 bg-slate-950/40 px-4 py-8 text-center space-y-1">
          <div className="text-sm font-semibold text-slate-300">
            {hasActiveFilters
              ? "No signals match the active filters."
              : "No forward signals recorded yet."}
          </div>
          <div className="text-xs text-slate-500">
            {hasActiveFilters
              ? "Try switching back to All Tickers, All Tiers, or All statuses."
              : "New closed-hour live v3 setups will appear here automatically during regular U.S. market hours (Mon–Fri, 9:30–16:00 ET)."}
          </div>
        </div>
      ) : (
        <div className="overflow-x-auto rounded-xl border border-white/5 bg-slate-950/40">
          <table className="w-full text-left border-collapse text-xs">
            <thead>
              <tr className="border-b border-white/5 text-[10px] uppercase tracking-wider text-slate-500">
                <th className="py-2.5 pl-3 pr-2 w-7"></th>
                <th className="py-2.5 px-3">Closed Bar</th>
                <th className="py-2.5 px-3">Symbol</th>
                <th className="py-2.5 px-3">Tier &amp; Score</th>
                <th className="py-2.5 px-3">Entry → Exit</th>
                <th className="py-2.5 px-3">Outcome / Barrier</th>
                <th className="py-2.5 px-3">vs Bench</th>
                <th className="py-2.5 px-3">Strategy</th>
                <th className="py-2.5 px-3 text-right">Alert</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-white/5">
              {signals.map((sig) => (
                <LedgerRow
                  key={sig.id}
                  sig={sig}
                  expanded={expandedId === sig.id}
                  onToggle={() =>
                    setExpandedId((curr) => (curr === sig.id ? null : sig.id))
                  }
                  onSelectSymbol={onSelectSymbol}
                />
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}

function LedgerRow({
  sig,
  expanded,
  onToggle,
  onSelectSymbol,
}: {
  sig: SignalLedgerEntry;
  expanded: boolean;
  onToggle: () => void;
  onSelectSymbol: (symbol: string) => void;
}) {
  const isHc = sig.conformalTier === "high_conviction";
  const checklist = Array.isArray(sig.checklist) ? sig.checklist : [];
  const barLabel = (() => {
    try {
      return format(new Date(sig.bucketHour), "MMM d, h:mm a");
    } catch {
      return sig.bucketHour;
    }
  })();

  return (
    <>
      <tr className="hover:bg-white/[0.02] transition-colors">
        <td className="py-2.5 pl-3 pr-1">
          <button
            type="button"
            onClick={onToggle}
            aria-label={expanded ? "Collapse details" : "Expand details"}
            className="text-slate-500 hover:text-slate-200 transition-colors"
          >
            {expanded ? (
              <ChevronDown className="w-3.5 h-3.5" />
            ) : (
              <ChevronRight className="w-3.5 h-3.5" />
            )}
          </button>
        </td>
        <td className="py-2.5 px-3 text-slate-300 whitespace-nowrap tabular-nums">
          {barLabel}
        </td>
        <td className="py-2.5 px-3 whitespace-nowrap">
          <button
            type="button"
            onClick={() => onSelectSymbol(sig.symbol)}
            className="font-bold text-indigo-300 hover:text-indigo-200 hover:underline transition-colors"
          >
            {sig.symbol}
          </button>
        </td>
        <td className="py-2.5 px-3 whitespace-nowrap">
          <span
            className={cn(
              "inline-flex items-center gap-1 px-2 py-0.5 rounded border text-[10px] font-bold uppercase tracking-wider tabular-nums",
              isHc
                ? "bg-amber-500/15 text-amber-300 border-amber-400/35"
                : sig.conformalTier === "standard_buy"
                  ? "bg-teal-500/10 text-teal-300 border-teal-500/25"
                  : "bg-slate-800/80 text-slate-400 border-white/10",
            )}
          >
            {isHc ? "★ HC" : sig.conformalTier === "standard_buy" ? "STD" : "ABS"}{" "}
            {Math.round(sig.score)}%
          </span>
        </td>
        <td className="py-2.5 px-3 text-slate-200 whitespace-nowrap tabular-nums">
          ${sig.entryPrice.toFixed(2)}
          {sig.exitPrice != null ? (
            <span className="text-slate-400"> → ${sig.exitPrice.toFixed(2)}</span>
          ) : (
            <span className="text-slate-500"> → —</span>
          )}
        </td>
        <td className="py-2.5 px-3 whitespace-nowrap tabular-nums">
          {sig.status === "good" ? (
            <span className="font-bold text-emerald-400">
              GOOD {fmtSignedPct(sig.realizedReturnPct)}
            </span>
          ) : sig.status === "bad" ? (
            <span className="font-bold text-rose-400">
              BAD {fmtSignedPct(sig.realizedReturnPct)}
            </span>
          ) : sig.status === "expired" ? (
            <span className="text-slate-400">
              EXPIRED ({sig.barsObserved}/{sig.horizonBars}h)
            </span>
          ) : (
            <span className="text-indigo-300">
              PENDING {sig.barsObserved}/{sig.horizonBars}h
              {sig.barrierPct != null ? (
                <span className="text-slate-500">
                  {" "}
                  (±{sig.barrierPct.toFixed(1)}%)
                </span>
              ) : null}
            </span>
          )}
        </td>
        <td
          className={cn(
            "py-2.5 px-3 whitespace-nowrap tabular-nums font-medium",
            sig.excessReturnVsFuturePct == null
              ? "text-slate-500"
              : sig.excessReturnVsFuturePct >= 0
                ? "text-emerald-300"
                : "text-rose-300",
          )}
        >
          {fmtSignedPct(sig.excessReturnVsFuturePct)}
        </td>
        <td className="py-2.5 px-3 text-slate-300 max-w-[220px] truncate">
          {sig.strategy}
        </td>
        <td className="py-2.5 px-3 text-right whitespace-nowrap">
          {sig.alertSentAt ? (
            <span
              className="text-[10px] font-bold uppercase tracking-wider text-emerald-300"
              title={`Delivered via ${sig.alertChannel ?? "webhook"} at ${sig.alertSentAt}`}
            >
              Sent
            </span>
          ) : (
            <span className="text-slate-600">—</span>
          )}
        </td>
      </tr>
      {expanded && (
        <tr className="bg-slate-950/70">
          <td colSpan={9} className="px-6 py-4">
            <div className="grid grid-cols-1 md:grid-cols-2 gap-4 text-[11px]">
              <div className="space-y-1.5">
                <div className="text-[10px] font-bold uppercase tracking-wider text-slate-500">
                  Frozen Emission Checklist
                </div>
                {checklist.length > 0 ? (
                  <ul className="space-y-1 text-slate-300">
                    {checklist.map((item, idx) => (
                      <li key={`${sig.id}-chk-${idx}`} className="flex gap-2">
                        <span className="text-slate-500">•</span>
                        <span>{item}</span>
                      </li>
                    ))}
                  </ul>
                ) : (
                  <div className="text-slate-500">No checklist recorded.</div>
                )}
              </div>
              <div className="space-y-2">
                <div className="text-[10px] font-bold uppercase tracking-wider text-slate-500">
                  Frozen Factor Snapshot
                </div>
                <div className="grid grid-cols-2 sm:grid-cols-3 gap-2 tabular-nums">
                  <TelemetryItem
                    label="Support / Res"
                    value={
                      sig.supportPrice != null || sig.resistancePrice != null
                        ? `${sig.supportPrice != null ? `$${sig.supportPrice.toFixed(2)}` : "—"} / ${sig.resistancePrice != null ? `$${sig.resistancePrice.toFixed(2)}` : "—"}`
                        : "—"
                    }
                  />
                  <TelemetryItem
                    label="Hourly ATR"
                    value={
                      sig.hourlyAtr != null ? `$${sig.hourlyAtr.toFixed(2)}` : "—"
                    }
                  />
                  <TelemetryItem
                    label="Cal. Hit Prob"
                    value={fmtRate(sig.calibratedHitProb)}
                  />
                  <TelemetryItem
                    label="RVOL"
                    value={sig.rvol != null ? `${sig.rvol.toFixed(2)}×` : "—"}
                  />
                  <TelemetryItem
                    label="Sent Z (28d)"
                    value={
                      sig.sentimentZScore != null
                        ? `${sig.sentimentZScore >= 0 ? "+" : ""}${sig.sentimentZScore.toFixed(2)}`
                        : "—"
                    }
                  />
                  <TelemetryItem
                    label="Lead r (28d)"
                    value={
                      sig.trailingLeadR != null
                        ? `${sig.trailingLeadR >= 0 ? "+" : ""}${sig.trailingLeadR.toFixed(3)}`
                        : "—"
                    }
                  />
                  <TelemetryItem
                    label="VIX"
                    value={sig.vixPrice != null ? sig.vixPrice.toFixed(1) : "—"}
                  />
                  <TelemetryItem
                    label="Earnings In"
                    value={
                      sig.daysToEarnings != null
                        ? `${sig.daysToEarnings}d`
                        : "—"
                    }
                  />
                  <TelemetryItem
                    label="Alert Channel"
                    value={sig.alertChannel ?? "—"}
                  />
                </div>
              </div>
            </div>
          </td>
        </tr>
      )}
    </>
  );
}

function TelemetryItem({ label, value }: { label: string; value: string }) {
  return (
    <div className="rounded-lg border border-white/5 bg-slate-900/60 px-2.5 py-1.5">
      <div className="text-[9px] uppercase tracking-wider text-slate-500">
        {label}
      </div>
      <div className="text-xs font-semibold text-slate-200 mt-0.5">{value}</div>
    </div>
  );
}

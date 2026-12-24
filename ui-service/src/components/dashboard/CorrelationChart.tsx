import React from "react";
import {
  ComposedChart,
  ReferenceArea,
  XAxis,
  YAxis,
  Tooltip,
  Bar,
  Area,
  Line,
  ReferenceLine,
  ResponsiveContainer,
  CartesianGrid,
  Cell,
  type TooltipContentProps,
  type TooltipValueType,
} from "recharts";
import { BarChart2 } from "lucide-react";
import { format } from "date-fns";
import { cn } from "./utils";
import type { CorrelationBucket } from "../types";
import type { DashboardDataProps } from "../hooks/useDashboardData";

interface DisplayCorrelationBucket extends CorrelationBucket {
  positiveCount: number;
  neutralCount: number;
  negativeCount: number;
  sentimentCiBand: [number, number] | null;
}

interface OpportunityDotProps {
  cx?: number;
  cy?: number;
  payload?: CorrelationBucket;
  value?: unknown;
}

type CorrelationTooltipProps = TooltipContentProps<
  TooltipValueType,
  string | number
>;

// A buy signal fires wherever the algo score clears its threshold; the marker's
// GLYPH (not its color) reports how that signal turned out, so it never reads as
// the emerald/rose the sentiment bars use. The accent is a deliberately
// non-sentiment sky/amber/slate, secondary to the shape:
//   up-arrow (sky)    = good    -> price rose after the signal (profitable)
//   down-arrow (amber)= bad     -> price dropped (false signal)
//   dot (slate)       = pending -> not enough forward data yet (pulses)
const CustomizedOpportunityDot = (props: OpportunityDotProps) => {
  const { cx, cy, payload, value } = props;
  if (!payload || !payload.buySignal || value == null) return null;
  if (cx == null || cy == null) return null;

  const quality = payload.signalQuality === "bad" ? "bad" : payload.signalQuality === "pending" ? "pending" : "good";
  const accent = quality === "good" ? "#38bdf8" : quality === "bad" ? "#fb923c" : "#94a3b8";
  const isHighConviction = payload.conformalTier === "high_conviction";
  const r = 6.5;

  return (
    <g key={`buy-dot-${payload.timestamp}`}>
      {isHighConviction && (
        <circle
          cx={cx}
          cy={cy}
          r={r + 2.8}
          fill="none"
          stroke="#fbbf24"
          strokeWidth={1.3}
          strokeOpacity={0.9}
        />
      )}
      {quality === "pending" && (
        <circle
          cx={cx} cy={cy} r={r} fill="none" stroke={accent} strokeWidth={1.5} strokeOpacity={0.7}
          className="animate-ping" style={{ transformOrigin: `${cx}px ${cy}px` }}
        />
      )}
      {/* Dark badge so the glyph reads against both the yellow price line and the chart background. */}
      <circle cx={cx} cy={cy} r={r} fill="#0f172a" stroke={accent} strokeWidth={1.5} />
      {quality === "good" && (
        <path
          d={`M ${cx} ${cy - 3.3} L ${cx - 3.2} ${cy + 2.4} L ${cx + 3.2} ${cy + 2.4} Z`}
          fill={accent} stroke={accent} strokeWidth={0.5} strokeLinejoin="round"
        />
      )}
      {quality === "bad" && (
        <path
          d={`M ${cx} ${cy + 3.3} L ${cx - 3.2} ${cy - 2.4} L ${cx + 3.2} ${cy - 2.4} Z`}
          fill={accent} stroke={accent} strokeWidth={0.5} strokeLinejoin="round"
        />
      )}
      {quality === "pending" && (
        <circle cx={cx} cy={cy} r={1.7} fill={accent} />
      )}
    </g>
  );
};

const CorrelationTooltip = ({
  active,
  payload,
  label,
}: CorrelationTooltipProps) => {
  if (!active || payload.length === 0) return null;

  const data = payload[0].payload as DisplayCorrelationBucket | undefined;
  if (!data) return null;

  const formattedLabel =
    typeof label === "string" || typeof label === "number"
      ? format(new Date(label), "MMM d, yyyy h:mm a")
      : "";

  return (
    <div className="bg-slate-900/90 border border-slate-700 p-3 rounded-lg backdrop-blur-md shadow-xl text-sm min-w-[200px]">
      <p className="text-slate-300 font-medium mb-3 pb-2 border-b border-white/5">
        {formattedLabel}
      </p>
      {payload.map((entry, index) => {
        const dataKey = entry.dataKey;
        if (dataKey === "sentimentCiBand") return null;
        const isDollar =
          dataKey === "rawPrice" ||
          dataKey === "supportPrice" ||
          dataKey === "resistancePrice";
        const isFuture = dataKey === "futurePct";
        const isSentimentIndex =
          typeof entry.name === "string" && entry.name.includes("Index");
        const isVolume =
          dataKey === "positive" ||
          dataKey === "neutral" ||
          dataKey === "negative";
        let display: string;

        if (typeof entry.value !== "number") {
          display = String(entry.value ?? "");
        } else if (isDollar) {
          display = `$${Math.round(entry.value)}`;
        } else if (isFuture) {
          display = `${entry.value > 0 ? "+" : ""}${entry.value.toFixed(1)}%`;
        } else if (isSentimentIndex) {
          display = `${entry.value > 0 ? "+" : ""}${(entry.value * 100).toFixed(1)}%`;
        } else if (isVolume) {
          const count =
            dataKey === "positive"
              ? data.positiveCount
              : dataKey === "neutral"
                ? data.neutralCount
                : data.negativeCount;
          display = `${Math.round(entry.value)}% (${count} ${count === 1 ? "post" : "posts"})`;
        } else {
          display = Number.isInteger(entry.value)
            ? `${entry.value}`
            : entry.value.toFixed(2);
        }

        return (
          <div
            key={`${String(dataKey)}-${index}`}
            className="flex justify-between items-center gap-4 mb-1.5"
          >
            <div className="flex items-center gap-2">
              <div
                className="w-2 h-2 rounded-full shadow-sm"
                style={{ backgroundColor: entry.color }}
              ></div>
              <span className="text-slate-400 text-xs">{entry.name}</span>
            </div>
            <span className="text-white font-semibold text-xs">{display}</span>
          </div>
        );
      })}
      {typeof data.sentimentCiLow === "number" &&
        typeof data.sentimentCiHigh === "number" && (
          <div className="mt-2.5 pt-2.5 border-t border-white/5">
            <div className="flex items-center justify-between gap-3 mb-1">
              <span className="text-[10px] font-bold text-slate-500 uppercase tracking-wider">
                95% Sentiment CI
              </span>
              <span
                className={cn(
                  "text-[10px] font-semibold px-1.5 py-0.5 rounded border",
                  data.sentimentSignificant
                    ? data.sentimentCiLow > 0
                      ? "bg-emerald-500/15 text-emerald-300 border-emerald-500/30"
                      : "bg-rose-500/15 text-rose-300 border-rose-500/30"
                    : "bg-slate-500/10 text-slate-400 border-slate-500/20",
                )}
              >
                {data.sentimentSignificant ? "Significant" : "Within Noise"}
              </span>
            </div>
            <div className="flex items-center justify-between gap-4 text-xs tabular-nums">
              <span className="text-slate-400">
                {data.sentimentBoundMethod === "empirical_bernstein"
                  ? "Empirical Bernstein"
                  : "Hoeffding"}
                {typeof data.effectiveSampleSize === "number"
                  ? ` · Neff ${data.effectiveSampleSize.toFixed(1)}`
                  : ""}
              </span>
              <span className="text-white font-semibold">
                [{data.sentimentCiLow > 0 ? "+" : ""}
                {Math.round(data.sentimentCiLow * 100)}%,{" "}
                {data.sentimentCiHigh > 0 ? "+" : ""}
                {Math.round(data.sentimentCiHigh * 100)}%]
              </span>
            </div>
            {typeof data.sentimentZScore === "number" && (
              <div className="mt-1 flex items-center justify-between gap-4 text-[10px] text-slate-400 tabular-nums">
                <span>vs. 28d Ticker Baseline</span>
                <span className="text-slate-200 font-semibold">
                  {data.sentimentZScore >= 0 ? "+" : ""}
                  {data.sentimentZScore.toFixed(2)}σ
                </span>
              </div>
            )}
            {(typeof data.newsSentiment === "number" ||
              typeof data.socialSentiment === "number") && (
              <div className="mt-1 flex items-center justify-between gap-4 text-[10px] text-slate-400 tabular-nums">
                <span>News / Social</span>
                <span className="text-slate-200 font-semibold">
                  {typeof data.newsSentiment === "number"
                    ? `${data.newsSentiment > 0 ? "+" : ""}${Math.round(data.newsSentiment * 100)}%`
                    : "—"}
                  {" / "}
                  {typeof data.socialSentiment === "number"
                    ? `${data.socialSentiment > 0 ? "+" : ""}${Math.round(data.socialSentiment * 100)}%`
                    : "—"}
                </span>
              </div>
            )}
            {typeof data.rvol === "number" && (
              <div className="mt-1 flex items-center justify-between gap-4 text-[10px] text-slate-400 tabular-nums">
                <span>Hour-of-Day RVOL</span>
                <span
                  className={cn(
                    "font-semibold",
                    data.rvol >= 1.2 ? "text-emerald-300" : "text-slate-200",
                  )}
                >
                  {data.rvol.toFixed(2)}×
                </span>
              </div>
            )}
            {typeof data.daysToEarnings === "number" && data.daysToEarnings <= 7 && (
              <div className="mt-1 flex items-center justify-between gap-4 text-[10px] text-slate-400 tabular-nums">
                <span>Next Earnings</span>
                <span
                  className={cn(
                    "font-semibold",
                    data.daysToEarnings <= 3 ? "text-amber-300" : "text-slate-200",
                  )}
                >
                  {data.daysToEarnings === 0 ? "Today" : `in ${data.daysToEarnings}d`}
                </span>
              </div>
            )}
            {typeof data.trailingLeadR === "number" && (
              <div className="mt-1 flex items-center justify-between gap-4 text-[10px] text-slate-400 tabular-nums">
                <span>28d Lead r (+1..4h)</span>
                <span
                  className={cn(
                    "font-semibold",
                    data.trailingLeadR >= 0.1
                      ? "text-emerald-300"
                      : "text-amber-300",
                  )}
                >
                  {data.trailingLeadR >= 0 ? "+" : ""}
                  {data.trailingLeadR.toFixed(2)}
                </span>
              </div>
            )}
          </div>
        )}
      {data.buySignal && (
        <div className="mt-3 pt-3 border-t border-white/5">
          <div className="text-[10px] font-bold text-slate-500 uppercase tracking-wider mb-1">
            Algorithmic Signal (Triple-Barrier)
          </div>
          <div
            className={cn(
              "flex items-center gap-2 text-xs font-semibold px-2.5 py-1.5 rounded-md",
              data.signalQuality === "good"
                ? "bg-sky-500/10 text-sky-400 border border-sky-500/20"
                : data.signalQuality === "bad"
                  ? "bg-amber-500/10 text-amber-400 border border-amber-500/20"
                  : "bg-slate-500/10 text-slate-300 border border-slate-500/20",
            )}
          >
            <span
              className={cn(
                "w-3 text-center text-sm font-bold leading-none",
                data.signalQuality === "pending" && "animate-pulse",
              )}
            >
              {data.signalQuality === "good"
                ? "▲"
                : data.signalQuality === "bad"
                  ? "▼"
                  : "⋯"}
            </span>
            <span>
              {data.signalQuality === "good"
                ? "Target Hit"
                : data.signalQuality === "bad"
                  ? "Stopped / Expired"
                  : "Pending (In Window)"}
              {typeof data.signalReturnPct === "number"
                ? ` (${data.signalReturnPct >= 0 ? "+" : ""}${data.signalReturnPct.toFixed(2)}%)`
                : ""}
            </span>
          </div>
          {typeof data.signalBarrierPct === "number" && (
            <div className="mt-1 flex items-center justify-between text-[10px] text-slate-400 tabular-nums">
              <span>Vol Barrier</span>
              <span>
                ±{data.signalBarrierPct.toFixed(2)}% · {data.signalHorizonBars ?? 6}h open
              </span>
            </div>
          )}
          {data.conformalTier && (
            <div className="mt-1 flex items-center justify-between text-[10px] tabular-nums">
              <span className="text-slate-400">Conformal Tier</span>
              <span
                className={cn(
                  "font-bold",
                  data.conformalTier === "high_conviction"
                    ? "text-amber-300"
                    : "text-slate-300",
                )}
              >
                {data.conformalTier === "high_conviction"
                  ? "★ High Conviction"
                  : "Standard"}
                {typeof data.conformalThresholdPct === "number"
                  ? ` (q=${Math.round(data.conformalThresholdPct)}%)`
                  : ""}
              </span>
            </div>
          )}
          {typeof data.calibratedHitProb === "number" && (
            <div className="mt-0.5 flex items-center justify-between text-[10px] text-slate-400 tabular-nums">
              <span>28d Calibrated Hit Prob</span>
              <span className="font-semibold text-emerald-300">
                {(data.calibratedHitProb * 100).toFixed(0)}%
              </span>
            </div>
          )}
        </div>
      )}
    </div>
  );
};

export default function CorrelationChart({ state, setters }: DashboardDataProps) {
  const { symbol, futureSymbol, hours, chartView, correlationData, showSR, selectedHour, hideExtended, hasHydrated } = state;
  const futureLabel = futureSymbol ? `${futureSymbol} Futures` : "NQ=F Futures";
  const { setChartView, setSelectedHour, setHideExtended } = setters;
  const [showCiBand, setShowCiBand] = React.useState(false);

  const displayData = React.useMemo<DisplayCorrelationBucket[]>(() => {
    if (!correlationData?.data) return [];
    const rows = hideExtended
      ? correlationData.data.filter((d) => d.isMarketOpen)
      : correlationData.data;
    // Volume bars render as a 100% stacked chart: normalize the sentiment mix to
    // percentages so each hour's bar is the same height and the positive/neutral/
    // negative split is directly comparable regardless of absolute volume. The raw
    // counts are preserved as *Count for the tooltip.
    return rows.map((d) => {
      const pos = d.positive ?? 0;
      const neu = d.neutral ?? 0;
      const neg = d.negative ?? 0;
      const total = pos + neu + neg;
      const sentimentCiBand: [number, number] | null =
        typeof d.sentimentCiLow === "number" &&
        typeof d.sentimentCiHigh === "number"
          ? [d.sentimentCiLow, d.sentimentCiHigh]
          : null;
      return {
        ...d,
        positiveCount: pos,
        neutralCount: neu,
        negativeCount: neg,
        sentimentCiBand,
        positive: total ? (pos / total) * 100 : 0,
        neutral: total ? (neu / total) * 100 : 0,
        negative: total ? (neg / total) * 100 : 0,
      };
    });
  }, [correlationData, hideExtended]);

  // The right axis now carries only the NQ Futures line (cumulative % vs the
  // latest future price). Fit it to that series with a little padding; price and
  // support/resistance moved to the left dollar axis.
  const rightDomain = React.useMemo<[number | string, number | string]>(() => {
    const vals: number[] = [];
    for (const d of displayData ?? []) {
      if (typeof d.futurePct === "number") vals.push(d.futurePct);
    }
    if (vals.length === 0) return ["auto", "auto"];
    const lo = Math.min(...vals);
    const hi = Math.max(...vals);
    const pad = (hi - lo) * 0.1 || 1;
    return [lo - pad, hi + pad];
  }, [displayData]);

  const signalStats = React.useMemo(() => {
    let good = 0;
    let bad = 0;
    let pending = 0;
    let retSum = 0;
    let retCount = 0;
    let grossWin = 0;
    let grossLoss = 0;
    for (const b of correlationData.data) {
      if (!b.buySignal) continue;
      if (b.signalQuality === "good") good += 1;
      else if (b.signalQuality === "bad") bad += 1;
      else pending += 1;
      if (
        (b.signalQuality === "good" || b.signalQuality === "bad") &&
        typeof b.signalReturnPct === "number" &&
        Number.isFinite(b.signalReturnPct)
      ) {
        retSum += b.signalReturnPct;
        retCount += 1;
        if (b.signalReturnPct > 0) grossWin += b.signalReturnPct;
        else if (b.signalReturnPct < 0) grossLoss += -b.signalReturnPct;
      }
    }
    const resolved = good + bad;
    const hitRate = resolved > 0 ? good / resolved : null;
    const avgRet = retCount > 0 ? retSum / retCount : null;
    const profitFactor =
      grossLoss > 0 ? grossWin / grossLoss : grossWin > 0 ? Infinity : null;
    return { good, bad, pending, resolved, hitRate, avgRet, profitFactor };
  }, [correlationData.data]);

  const formatXAxis = (t: string) => {
    if (hours <= 24) return format(new Date(t), "h:mm a");
    if (hours <= 168) return format(new Date(t), "MMM d, h a");
    return format(new Date(t), "MMM d");
  };

  // Dynamic Support and Resistance lines are now rendered as curve series,
  // and their local values are displayed inside the tooltip for each bucket.

  return (
    <section className="bg-slate-900/40 backdrop-blur-xl border border-white/5 rounded-2xl p-4 sm:p-6 shadow-2xl h-full flex flex-col">
      <div className="flex flex-col gap-3 mb-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-3">
            <h2 className="text-lg font-bold flex items-center gap-2 text-white">
              <BarChart2 className="w-5 h-5 text-indigo-400 shrink-0" />
              Sentiment vs. Price Correlation
            </h2>
            <div className="flex flex-wrap items-center bg-slate-950/60 p-0.5 rounded-lg border border-white/5">
              <button
                type="button"
                onClick={() => setChartView("volume")}
                className={cn(
                  "px-2.5 py-1 text-xs font-semibold rounded-md transition-all cursor-pointer",
                  chartView === "volume" ? "bg-indigo-500 text-white shadow-md" : "text-slate-400 hover:text-slate-200"
                )}
              >
                Volume
              </button>
              <button
                type="button"
                onClick={() => setChartView("sentiment")}
                className={cn(
                  "px-2.5 py-1 text-xs font-semibold rounded-md transition-all cursor-pointer",
                  chartView === "sentiment" ? "bg-indigo-500 text-white shadow-md" : "text-slate-400 hover:text-slate-200"
                )}
              >
                Sentiment Trend
              </button>
              <div className="w-px h-4 bg-slate-700/50 mx-1 my-auto"></div>
              <button
                type="button"
                onClick={() => setHideExtended(!hideExtended)}
                className={cn(
                  "px-2.5 py-1 text-xs font-semibold rounded-md transition-all cursor-pointer",
                  hideExtended ? "bg-indigo-500/20 text-indigo-300 border border-indigo-500/30 shadow-md" : "text-slate-400 hover:text-slate-200"
                )}
              >
                {hideExtended ? "Show All Hours" : "Hide Closed"}
              </button>
              {chartView === "sentiment" && (
                <button
                  type="button"
                  onClick={() => setShowCiBand(!showCiBand)}
                  title="Toggle finite-sample 95% Hoeffding / Empirical Bernstein confidence band"
                  className={cn(
                    "px-2.5 py-1 text-xs font-semibold rounded-md transition-all cursor-pointer",
                    showCiBand ? "bg-indigo-500/20 text-indigo-300 border border-indigo-500/30 shadow-md" : "text-slate-400 hover:text-slate-200"
                  )}
                >
                  95% CI
                </button>
              )}
            </div>
          </div>
          {selectedHour ? (
            <span className="inline-flex items-center gap-1.5 text-xs bg-indigo-500/20 text-indigo-300 px-2.5 py-1 rounded-md border border-indigo-500/30">
              Hour: {format(new Date(selectedHour), "MMM d, h:mm a")}
              <button
                type="button"
                onClick={() => setSelectedHour(null)}
                className="hover:text-white transition-colors cursor-pointer ml-0.5"
                title="Clear hour selection"
              >
                ✕
              </button>
            </span>
          ) : (
            <span className="text-[11px] text-slate-500 hidden md:inline">
              Click any hour on the chart to drill down feed
            </span>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5 text-xs font-medium text-slate-400">
          {chartView === "volume" ? (
            <>
              <div className="flex items-center gap-1"><div className="w-3 h-3 rounded-sm bg-emerald-500"></div> Positive</div>
              <div className="flex items-center gap-1"><div className="w-3 h-3 rounded-sm bg-slate-500"></div> Neutral</div>
              <div className="flex items-center gap-1"><div className="w-3 h-3 rounded-sm bg-rose-500"></div> Negative</div>
            </>
          ) : (
            <>
              <div className="flex items-center gap-1"><div className="w-3 h-0.5 bg-[#818cf8]"></div> Sentiment Index</div>
              <div className="flex items-center gap-1"><div className="w-3 h-0.5 bg-[#06b6d4]"></div> Sentiment SMA</div>
              {showCiBand && (
                <div className="flex items-center gap-1" title="Finite-sample 95% Hoeffding / Empirical Bernstein confidence interval">
                  <div className="w-3 h-2 rounded-xs bg-indigo-400/25 border border-indigo-400/40"></div> 95% CI
                </div>
              )}
            </>
          )}
          <div className="hidden sm:block h-4 w-px bg-slate-700 mx-1"></div>
          <div className="flex items-center gap-1"><div className="w-3 h-0.5 bg-[#fbbf24]"></div> {symbol} Price</div>
          <div className="flex items-center gap-1"><div className="w-3 border-t-2 border-dashed border-[#8b5cf6]"></div> {futureLabel}</div>
          <div className="hidden sm:block h-4 w-px bg-slate-700 mx-1"></div>
          <div className="flex items-center gap-1" title="Buy signal hit — reached volatility-scaled profit barrier before stop-out within 6 trading hours">
            <svg width="13" height="13" viewBox="0 0 13 13" className="shrink-0">
              <circle cx="6.5" cy="6.5" r="5.6" fill="#0f172a" stroke="#38bdf8" strokeWidth="1.2" />
              <path d="M6.5 3.2 L4 9 L9 9 Z" fill="#38bdf8" stroke="#38bdf8" strokeWidth="0.4" strokeLinejoin="round" />
            </svg>
            Signal hit
          </div>
          <div className="flex items-center gap-1" title="Buy signal missed — stopped out or expired without hitting volatility-scaled barrier within 6 trading hours">
            <svg width="13" height="13" viewBox="0 0 13 13" className="shrink-0">
              <circle cx="6.5" cy="6.5" r="5.6" fill="#0f172a" stroke="#fb923c" strokeWidth="1.2" />
              <path d="M6.5 9.8 L4 4 L9 4 Z" fill="#fb923c" stroke="#fb923c" strokeWidth="0.4" strokeLinejoin="round" />
            </svg>
            Signal missed
          </div>
          <div className="flex items-center gap-1" title="High-conviction Mondrian conformal signal — score strictly exceeds causal 28d false-alarm ceiling (q_bad) with leading sentiment">
            <svg width="15" height="15" viewBox="0 0 15 15" className="shrink-0">
              <circle cx="7.5" cy="7.5" r="6.4" fill="none" stroke="#fbbf24" strokeWidth="1.2" />
              <circle cx="7.5" cy="7.5" r="4.3" fill="#0f172a" stroke="#38bdf8" strokeWidth="1" />
            </svg>
            Conformal
          </div>
          {signalStats.resolved > 0 && (
            <span
              className={cn(
                "inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-md border text-[11px] font-semibold tabular-nums",
                signalStats.resolved < 5
                  ? "bg-slate-900/70 text-slate-300 border-white/10"
                  : (signalStats.hitRate ?? 0) >= 0.45 &&
                      (signalStats.profitFactor ?? 0) >= 1.15
                    ? "bg-emerald-500/10 text-emerald-300 border-emerald-500/25"
                    : (signalStats.profitFactor ?? 1) < 0.9
                      ? "bg-amber-500/10 text-amber-300 border-amber-500/25"
                      : "bg-slate-900/70 text-slate-200 border-white/10",
              )}
              title={`Visible window triple-barrier scorecard for ${symbol}${
                signalStats.pending > 0 ? ` (${signalStats.pending} pending)` : ""
              }${signalStats.resolved < 5 ? " — low sample (<5 resolved)" : ""}`}
            >
              <span>
                {signalStats.good}/{signalStats.resolved} hits (
                {Math.round((signalStats.hitRate ?? 0) * 100)}%)
              </span>
              {signalStats.avgRet !== null && (
                <span>
                  · {signalStats.avgRet >= 0 ? "+" : ""}
                  {signalStats.avgRet.toFixed(2)}% avg
                </span>
              )}
              {signalStats.profitFactor !== null && (
                <span>
                  · PF{" "}
                  {Number.isFinite(signalStats.profitFactor)
                    ? signalStats.profitFactor.toFixed(2)
                    : "∞"}
                </span>
              )}
              {signalStats.resolved < 5 && (
                <span className="text-[10px] text-slate-400 font-normal">(low n)</span>
              )}
            </span>
          )}
          {showSR && (
            <>
              <div className="hidden sm:block h-4 w-px bg-slate-700 mx-1"></div>
              <div className="flex items-center gap-3 whitespace-nowrap">
                <div className="flex items-center gap-1"><div className="w-3 border-t border-dashed border-[#10b981]"></div> Support</div>
                <div className="flex items-center gap-1"><div className="w-3 border-t border-dashed border-[#f43f5e]"></div> Resistance</div>
              </div>
            </>
          )}
        </div>
      </div>
      <div className="flex-1 min-h-[420px]">
        {!hasHydrated ? (
          <div className="w-full h-full rounded-xl bg-slate-950/40 border border-white/5 animate-pulse flex items-center justify-center text-xs text-slate-500">
            Loading correlation chart...
          </div>
        ) : (
        <ResponsiveContainer width="100%" height="100%">
          <ComposedChart 
            data={displayData} 
            margin={{ top: 10, right: 10, bottom: 0, left: -20 }}
            onClick={(chartState) => {
              if (typeof chartState.activeLabel === "string") {
                setSelectedHour(chartState.activeLabel);
              }
            }}
            style={{ cursor: 'pointer' }}
          >
            <defs>
              <linearGradient id="sentimentGrad" x1="0" y1="0" x2="0" y2="1">
                <stop offset="5%" stopColor="#818cf8" stopOpacity={0.25}/>
                <stop offset="95%" stopColor="#818cf8" stopOpacity={0.0}/>
              </linearGradient>
            </defs>

            <CartesianGrid stroke="#1e293b" vertical={false} strokeDasharray="3 3" />
            
            {!hideExtended && correlationData.closedRegions.map((region, idx) => (
              <ReferenceArea key={idx} x1={region.start} x2={region.end} fill="#0f172a" fillOpacity={0.6} yAxisId="left" />
            ))}

            {selectedHour && (
              <ReferenceArea x1={selectedHour} x2={selectedHour} fill="#818cf8" fillOpacity={0.2} yAxisId="left" />
            )}
            
            <XAxis 
              dataKey="timestamp" tickFormatter={formatXAxis} stroke="#64748b" tickLine={false} axisLine={false} dy={10} minTickGap={40} tick={{ fontSize: 12 }}
            />

            {/* Volume view: left axis is the price in whole dollars. */}
            <YAxis
              yAxisId="dollar" orientation="left" hide={chartView === 'sentiment'}
              stroke="#64748b" tickLine={false} axisLine={false} tick={{ fontSize: 12 }}
              domain={['auto', 'auto']} tickFormatter={(v) => `$${Math.round(v)}`}
            />
            {/* Sentiment view: left axis is the sentiment index (±100%). */}
            <YAxis
              yAxisId="left" orientation="left" hide={chartView !== 'sentiment'}
              stroke="#64748b" tickLine={false} axisLine={false} tick={{ fontSize: 12 }}
              domain={[-1.1, 1.1]}
              tickFormatter={(v) => `${v > 0 ? '+' : ''}${Math.round(v * 100)}%`}
            />
            {/* Hidden scale for the de-emphasized social-volume bars. Bars are
                normalized to a 100% stack, so the domain is fixed at 0–100. */}
            <YAxis yAxisId="volume" orientation="left" hide domain={[0, 100]} />
            
            <YAxis
              yAxisId="right" orientation="right" tickFormatter={(v) => `${v > 0 ? '+' : ''}${Number(v).toFixed(1)}%`}
              stroke="#64748b" tickLine={false} axisLine={false} tick={{ fontSize: 12 }}
              domain={rightDomain}
            />

            <Tooltip content={CorrelationTooltip} />

            {chartView === "volume" ? (
              <>
                <Bar yAxisId="volume" dataKey="positive" name="Positive Posts" stackId="a" fill="#10b981" fillOpacity={0.35} barSize={12} radius={[0, 0, 0, 0]} isAnimationActive={false} />
                <Bar yAxisId="volume" dataKey="neutral" name="Neutral Posts" stackId="a" fill="#64748b" fillOpacity={0.35} radius={[0, 0, 0, 0]} isAnimationActive={false} />
                <Bar yAxisId="volume" dataKey="negative" name="Negative Posts" stackId="a" fill="#f43f5e" fillOpacity={0.35} radius={[4, 4, 0, 0]} isAnimationActive={false} />
              </>
            ) : (
              <>
                {showCiBand && (
                  <Area
                    yAxisId="left"
                    type="monotone"
                    dataKey="sentimentCiBand"
                    name="95% Confidence Band"
                    stroke="none"
                    fill="#818cf8"
                    fillOpacity={0.10}
                    connectNulls={false}
                    isAnimationActive={false}
                  />
                )}
                <Area yAxisId="left" type="monotone" dataKey="sentimentIndex" name="Weighted Sentiment Index" stroke="#818cf8" strokeWidth={1.5} fill="url(#sentimentGrad)" isAnimationActive={false} />
                <Line yAxisId="left" type="monotone" dataKey="sentimentSMA" name="Sentiment SMA" stroke="#06b6d4" strokeWidth={3} dot={false} isAnimationActive={false} />
              </>
            )}

            <Line
              yAxisId="dollar" type="monotone" dataKey="rawPrice" name={`${symbol} Price`}
              stroke="#fbbf24" strokeWidth={3} dot={<CustomizedOpportunityDot />} connectNulls={true} isAnimationActive={false}
            />
            <Line
              yAxisId="right" type="monotone" dataKey="futurePct" name={futureLabel}
              stroke="#8b5cf6" strokeWidth={2} strokeDasharray="5 5" dot={false} connectNulls={true} isAnimationActive={false}
            />
            {showSR && correlationData.supportPrice > 0 && (
              <Line
                yAxisId="dollar" type="monotone" dataKey="supportPrice" name="Support Level"
                stroke="#10b981" strokeWidth={1.5} strokeDasharray="3 3" dot={false} connectNulls={true} isAnimationActive={false}
              />
            )}
            {showSR && correlationData.resistancePrice > 0 && (
              <Line
                yAxisId="dollar" type="monotone" dataKey="resistancePrice" name="Resistance Level"
                stroke="#f43f5e" strokeWidth={1.5} strokeDasharray="3 3" dot={false} connectNulls={true} isAnimationActive={false}
              />
            )}
          </ComposedChart>
        </ResponsiveContainer>
        )}
      </div>
      {chartView === "sentiment" && (
        <div className="mt-1">
          <div className="flex items-center gap-3 px-1 mb-1">
            <span className="text-xs font-medium text-slate-400">Sentiment Momentum</span>
            <div className="flex items-center gap-2 text-[10px] text-slate-500">
              <div className="flex items-center gap-1"><div className="w-2.5 h-2.5 rounded-sm bg-emerald-500"></div> Rising</div>
              <div className="flex items-center gap-1"><div className="w-2.5 h-2.5 rounded-sm bg-rose-500"></div> Falling</div>
            </div>
          </div>
          <div className="h-[90px]">
            <ResponsiveContainer width="100%" height="100%">
              <ComposedChart data={displayData} margin={{ top: 0, right: 10, bottom: 0, left: -20 }}>
                <CartesianGrid stroke="#1e293b" vertical={false} strokeDasharray="3 3" />
                <XAxis dataKey="timestamp" tickFormatter={formatXAxis} stroke="#64748b" tickLine={false} axisLine={false} dy={6} minTickGap={40} tick={{ fontSize: 10 }} />
                <YAxis stroke="#64748b" tickLine={false} axisLine={false} tick={{ fontSize: 10 }} domain={['auto', 'auto']} />
                <Tooltip contentStyle={{ backgroundColor: 'rgba(15, 23, 42, 0.9)', borderColor: '#334155', borderRadius: '8px', backdropFilter: 'blur(8px)' }} labelFormatter={(l) => format(new Date(l), "MMM d, yyyy h:mm a")} itemStyle={{ fontSize: '13px' }} formatter={(v) => [typeof v === 'number' ? v.toFixed(2) : v, "Momentum"]} />
                <ReferenceLine y={0} stroke="#475569" />
                <Bar dataKey="sentimentHist" name="Sentiment Momentum" isAnimationActive={false}>
                  {displayData.map((entry, idx) => (
                    <Cell key={idx} fill={(entry.sentimentHist ?? 0) >= 0 ? "#10b981" : "#f43f5e"} />
                  ))}
                </Bar>
              </ComposedChart>
            </ResponsiveContainer>
          </div>
        </div>
      )}
    </section>
  );
}

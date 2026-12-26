import React from "react";
import { Zap, TrendingUp } from "lucide-react";
import { cn } from "./utils";
import type { DashboardDataProps } from "../hooks/useDashboardData";

export default function OpportunityScanner({ state }: DashboardDataProps) {
  const { correlationData } = state;

  return (
    <section className={cn(
      "bg-slate-900/40 backdrop-blur-xl border rounded-2xl p-6 shadow-2xl relative overflow-hidden flex flex-col h-full transition-all duration-300",
      correlationData.opportunity
        ? (correlationData.opportunity.color === 'emerald' ? 'border-emerald-500/25 shadow-[0_0_20px_rgba(16,185,129,0.08)]' :
           correlationData.opportunity.color === 'teal' ? 'border-teal-500/25 shadow-[0_0_20px_rgba(20,184,166,0.08)]' :
           correlationData.opportunity.color === 'rose' ? 'border-rose-500/25 shadow-[0_0_20px_rgba(244,63,94,0.08)]' :
           'border-white/5')
        : 'border-white/5'
    )}>
      <div className="absolute top-0 right-0 p-4 opacity-[0.03] pointer-events-none">
        <Zap className="w-16 h-16 text-indigo-500" />
      </div>
      <h3 className="text-lg font-bold text-white flex items-center justify-between gap-2">
        <span className="flex items-center gap-2">
          <Zap className="w-4 h-4 text-indigo-400" />
          Opportunity Scanner
        </span>
        {correlationData.nextEarnings && correlationData.nextEarnings.daysUntil <= 14 && (
          <span
            className={cn(
              "text-[10px] font-bold px-2 py-0.5 rounded border uppercase tracking-wider tabular-nums",
              correlationData.nextEarnings.daysUntil <= 3
                ? "bg-amber-500/15 text-amber-300 border-amber-500/30"
                : "bg-slate-800/80 text-slate-300 border-white/10"
            )}
            title={`Scheduled ${correlationData.nextEarnings.reportDate}${
              correlationData.nextEarnings.reportHour
                ? ` (${correlationData.nextEarnings.reportHour.toUpperCase()})`
                : ""
            }`}
          >
            {correlationData.nextEarnings.daysUntil === 0
              ? "Earnings Today"
              : `Earnings in ${correlationData.nextEarnings.daysUntil}d`}
            {correlationData.nextEarnings.reportHour
              ? ` · ${correlationData.nextEarnings.reportHour.toUpperCase()}`
              : ""}
          </span>
        )}
      </h3>
      <p className="text-xs text-slate-400 mb-4">Real-time trade opportunity signals & strategies</p>

      {!correlationData.opportunity ? (
        <div className="text-slate-500 text-xs text-center py-8">Calculating opportunity parameters...</div>
      ) : (() => {
        const opp = correlationData.opportunity;

        const colorMap: Record<string, { bg: string, text: string, border: string, progress: string }> = {
          emerald: { bg: 'bg-emerald-500/10', text: 'text-emerald-400', border: 'border-emerald-500/20', progress: 'bg-emerald-500' },
          teal: { bg: 'bg-teal-500/10', text: 'text-teal-400', border: 'border-teal-500/20', progress: 'bg-teal-500' },
          slate: { bg: 'bg-slate-500/10', text: 'text-slate-400', border: 'border-white/10', progress: 'bg-slate-400' },
          rose: { bg: 'bg-rose-500/10', text: 'text-rose-400', border: 'border-rose-500/20', progress: 'bg-rose-500' },
        };
        const theme = colorMap[opp.color] || colorMap.slate;

        const has = (needle: string) =>
          opp.checklist.some((s: string) => s.toLowerCase().includes(needle));
        const checklistItems = [
          { key: "support", text: "Price near support zone", active: has("support"), penalty: false },
          { key: "crossover", text: "Variance-gated bullish crossover", active: has("crossover"), penalty: false },
          { key: "consensus", text: "News & social bullish consensus", active: has("consensus"), penalty: false },
          { key: "shock", text: "28d ticker-relative sentiment shock", active: has("shock"), penalty: false },
          { key: "rvol", text: "Volume absorption (RVOL ≥ 1.2×)", active: has("rvol"), penalty: false },
          { key: "valuation", text: "Favorable relative valuation", active: has("valued"), penalty: false },
          ...(has("resistance")
            ? [{ key: "resistance", text: "Price near resistance (-15% penalty)", active: true, penalty: true }]
            : []),
          ...(has("contradicting")
            ? [{ key: "neg-news", text: "Negative news contradiction (-15% penalty)", active: true, penalty: true }]
            : []),
          ...(has("low-volatility")
            ? [{ key: "low-vix", text: "Low-VIX chop regime (-10% penalty)", active: true, penalty: true }]
            : []),
          ...(has("opening-session")
            ? [{ key: "open-whipsaw", text: "Opening whipsaw window (-10% penalty)", active: true, penalty: true }]
            : []),
          ...(has("pre-earnings")
            ? [{ key: "pre-earnings", text: "Pre-earnings event window (-20% penalty)", active: true, penalty: true }]
            : []),
          ...(has("not leading")
            ? [{ key: "non-leading", text: "28d sentiment not leading price (-25% penalty)", active: true, penalty: true }]
            : []),
          ...(has("crowded")
            ? [{ key: "crowded-sma", text: "Crowded bullish euphoria (SMA > 0.15, -15% penalty)", active: true, penalty: true }]
            : []),
        ];

        const conformal = correlationData.conformalCalibration;

        return (
          <div className="space-y-5">
            <div>
              <div className="flex items-center justify-between gap-2 mb-2">
                <div className="flex items-center gap-1.5 flex-wrap">
                  <span className={cn("text-[10px] font-bold px-2 py-0.5 rounded border uppercase tracking-wider", theme.bg, theme.text, theme.border)}>
                    {opp.classification}
                  </span>
                  {conformal?.currentTier === "high_conviction" && (
                    <span
                      className="text-[10px] font-bold px-2 py-0.5 rounded border uppercase tracking-wider bg-amber-500/15 text-amber-300 border-amber-400/40"
                      title={`Exceeds causal 28d Mondrian false-alarm ceiling (${conformal.falseAlarmCeilingPct?.toFixed(0) ?? "--"}%) with leading sentiment`}
                    >
                      ★ Conformal
                    </span>
                  )}
                </div>
                <span className="text-xs font-bold text-white shrink-0">{Math.round(opp.score)}% Setup Score</span>
              </div>
              <div className="h-1.5 w-full bg-slate-800 rounded-full overflow-hidden">
                <div className={cn("h-full rounded-full transition-all duration-500", theme.progress)} style={{ width: `${opp.score}%` }}></div>
              </div>
              {conformal && (conformal.calibratedHitProb != null || conformal.falseAlarmCeilingPct != null) && (
                <div className="mt-2 flex items-center justify-between gap-2 text-[10px] text-slate-400 tabular-nums">
                  <span>
                    {conformal.calibratedHitProb != null ? (
                      <>
                        Est. Hit Prob:{" "}
                        <span className="font-bold text-emerald-300">
                          {(conformal.calibratedHitProb * 100).toFixed(0)}%
                        </span>
                        {conformal.calibratedHitProbLow != null && conformal.calibratedHitProbHigh != null
                          ? ` [${(conformal.calibratedHitProbLow * 100).toFixed(0)}–${(conformal.calibratedHitProbHigh * 100).toFixed(0)}%]`
                          : ""}
                      </>
                    ) : conformal.trailingHitRate != null ? (
                      <>
                        28d Hit:{" "}
                        <span className="font-semibold text-slate-200">
                          {(conformal.trailingHitRate * 100).toFixed(0)}%
                        </span>
                        {conformal.highConvictionHitRate != null && conformal.highConvictionResolved >= 5
                          ? ` (★ ${(conformal.highConvictionHitRate * 100).toFixed(0)}%)`
                          : ""}
                      </>
                    ) : (
                      "28d Calibration"
                    )}
                  </span>
                  {conformal.falseAlarmCeilingPct != null && (
                    <span
                      className="text-slate-400"
                      title={`Mondrian split-conformal false-alarm ceiling (q_bad, alpha=${conformal.alpha}) across ${conformal.trailingBadSamples} resolved losing signals in last ${conformal.windowDays}d`}
                    >
                      Alarm Cap:{" "}
                      <span className="font-semibold text-slate-200">
                        {Math.round(conformal.falseAlarmCeilingPct)}%
                      </span>
                    </span>
                  )}
                </div>
              )}
            </div>

            <div className="bg-slate-950/50 border border-white/5 rounded-xl p-4">
              <div className="text-[9px] font-bold text-slate-500 uppercase tracking-wider mb-1.5">Recommended Strategy</div>
              <div className="text-sm font-extrabold text-white flex items-center gap-1.5 mb-1">
                <TrendingUp className={cn("w-4 h-4 shrink-0", opp.score >= 50.0 ? "text-emerald-400" : "text-slate-400")} />
                {opp.strategy}
              </div>
              <p className="text-xs text-slate-400 leading-relaxed font-medium">{opp.description}</p>
            </div>

            {correlationData.volatilityForecast && (() => {
              const vf = correlationData.volatilityForecast;
              const volThemeMap: Record<string, string> = {
                sky: "bg-sky-500/10 text-sky-300 border-sky-500/25",
                slate: "bg-slate-700/40 text-slate-300 border-white/10",
                amber: "bg-amber-500/15 text-amber-300 border-amber-500/30",
                rose: "bg-rose-500/15 text-rose-300 border-rose-500/30",
              };
              const volBadge = volThemeMap[vf.color] || volThemeMap.slate;
              return (
                <div className="bg-slate-950/50 border border-white/5 rounded-xl p-3.5 space-y-2">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[9px] font-bold text-slate-500 uppercase tracking-wider">
                      Expected 6h Move
                    </span>
                    <span
                      className={cn(
                        "text-[9px] font-bold px-1.5 py-0.5 rounded border uppercase tracking-wider",
                        volBadge
                      )}
                      title={`11-feature HAR-v3 Ridge volatility model (${vf.modelSource})`}
                    >
                      {vf.regimeLabel}
                    </span>
                  </div>
                  <div className="flex items-baseline justify-between gap-2 tabular-nums">
                    <div className="flex items-baseline gap-2">
                      <span className="text-lg font-black text-white">
                        {vf.expected6hRangePct.toFixed(1)}%
                      </span>
                      {vf.expected6hMoveDollars != null && (
                        <span className="text-xs font-semibold text-slate-400">
                          ~${vf.expected6hMoveDollars.toFixed(2)} range
                        </span>
                      )}
                    </div>
                    {vf.volExpansionRatio != null && (
                      <span
                        className={cn(
                          "text-[11px] font-bold",
                          vf.volExpansionRatio >= 1.25
                            ? "text-amber-300"
                            : vf.volExpansionRatio <= 0.80
                              ? "text-sky-300"
                              : "text-slate-400"
                        )}
                        title={
                          vf.trailingExpected6hPct != null
                            ? `vs ${vf.trailingExpected6hPct.toFixed(1)}% trailing 6h range baseline`
                            : undefined
                        }
                      >
                        {vf.volExpansionRatio.toFixed(2)}× baseline
                      </span>
                    )}
                  </div>
                  {vf.expected6hRangeLowPct != null && vf.expected6hRangeHighPct != null && (
                    <div className="text-[10px] text-slate-400 tabular-nums">
                      {vf.conformalAlpha != null
                        ? `${Math.round((1 - vf.conformalAlpha) * 100)}% conformal band`
                        : "Conformal band"}
                      :{" "}
                      <span className="font-semibold text-slate-300">
                        {vf.expected6hRangeLowPct.toFixed(1)}–{vf.expected6hRangeHighPct.toFixed(1)}%
                      </span>
                    </div>
                  )}
                  {vf.implied6hRangePct != null && (
                    <div className="flex items-center justify-between gap-2 pt-1.5 border-t border-white/5 text-[10px] tabular-nums">
                      <div className="flex items-center gap-2 text-slate-400">
                        <span>
                          Implied 6h:{" "}
                          <span className="font-semibold text-slate-200">
                            {vf.implied6hRangePct.toFixed(1)}%
                          </span>
                          {vf.atmIvPct != null && ` (IV ${Math.round(vf.atmIvPct)}%)`}
                        </span>
                        {vf.putCallVolumeRatio != null && (
                          <span className="text-slate-500">
                            · P/C {vf.putCallVolumeRatio.toFixed(2)}
                          </span>
                        )}
                      </div>
                      {vf.volPricingEdgeLabel && (
                        <span
                          className={cn(
                            "text-[9px] font-bold px-1.5 py-0.5 rounded border uppercase tracking-wider shrink-0",
                            vf.volPricingEdge === "cheap_iv"
                              ? "bg-emerald-500/15 text-emerald-300 border-emerald-500/30"
                              : vf.volPricingEdge === "rich_iv"
                                ? "bg-amber-500/15 text-amber-300 border-amber-500/30"
                                : "bg-slate-700/40 text-slate-300 border-white/10"
                          )}
                          title={`Conformal interval edge vs implied${
                            vf.volEdgeRatio != null ? ` (ratio ${vf.volEdgeRatio.toFixed(2)}×)` : ""
                          }${
                            vf.optionsExpiration != null
                              ? ` (${vf.optionsExpiration}, ${vf.optionsDteDays ?? "?"} DTE)`
                              : ""
                          }`}
                        >
                          {vf.volPricingEdgeLabel}
                        </span>
                      )}
                    </div>
                  )}
                  {vf.drivers.length > 0 && (
                    <div className="flex flex-wrap gap-1.5">
                      {vf.drivers.slice(0, 3).map((driver) => (
                        <span
                          key={driver}
                          className="text-[9px] font-semibold px-1.5 py-0.5 rounded bg-slate-900/80 border border-white/5 text-slate-300"
                        >
                          {driver}
                        </span>
                      ))}
                    </div>
                  )}
                </div>
              );
            })()}

            <div className="space-y-2">
              <div className="text-[9px] font-bold text-slate-500 uppercase tracking-wider mb-2">Signal Checklist</div>
              {checklistItems.map((item) => (
                <div key={item.key} className="flex items-center gap-2.5">
                  <div className={cn(
                    "w-4 h-4 rounded-full flex items-center justify-center border text-[9px] font-bold shrink-0",
                    item.penalty
                      ? "bg-amber-500/15 text-amber-400 border-amber-500/30"
                      : item.active
                        ? "bg-emerald-500/10 text-emerald-400 border-emerald-500/20"
                        : "bg-slate-950 text-slate-600 border-white/5"
                  )}>
                    {item.penalty ? "!" : item.active ? "✓" : "○"}
                  </div>
                  <span className={cn(
                    "text-xs font-medium",
                    item.penalty ? "text-amber-300" : item.active ? "text-slate-200" : "text-slate-500"
                  )}>
                    {item.text}
                  </span>
                </div>
              ))}
            </div>

            {correlationData.recentSecFilings && correlationData.recentSecFilings.length > 0 && (
              <div className="pt-3 border-t border-white/5 space-y-2">
                <div className="text-[9px] font-bold text-slate-500 uppercase tracking-wider">
                  Recent SEC Filings (30d)
                </div>
                <div className="space-y-1.5">
                  {correlationData.recentSecFilings.slice(0, 4).map((f) => {
                    const isBuy = (f.formType === "4" || f.formType === "4/A") && f.transactionCode === "P";
                    const isSell = (f.formType === "4" || f.formType === "4/A") && f.transactionCode === "S";
                    const isDilution =
                      ["424B5", "S-3", "S-3ASR", "S-3/A"].includes(f.formType) ||
                      f.items.includes("3.02");
                    const isAdverse = f.items.some((it) => ["1.05", "2.06", "4.02", "5.02"].includes(it));
                    const badgeClass = isBuy
                      ? "bg-emerald-500/15 text-emerald-300 border-emerald-500/30"
                      : isDilution || isAdverse || isSell
                        ? "bg-amber-500/15 text-amber-300 border-amber-500/30"
                        : "bg-indigo-500/15 text-indigo-300 border-indigo-500/30";
                    const fmtUsd = (v?: number | null) =>
                      v == null || v <= 0
                        ? ""
                        : v >= 1_000_000
                          ? `$${(v / 1_000_000).toFixed(1)}M`
                          : `$${Math.round(v / 1_000)}k`;
                    const detail = isBuy
                      ? `Buy ${fmtUsd(f.dollarValue)} · ${f.insiderTitle || f.insiderName || "Insider"}`
                      : isSell
                        ? `Sale ${fmtUsd(f.dollarValue)} · ${f.insiderTitle || f.insiderName || "Insider"}`
                        : f.items.length > 0
                          ? `Items ${f.items.join(", ")}`
                          : f.formType;
                    const dateLabel = f.acceptedAt.slice(5, 10);
                    return (
                      <a
                        key={f.accessionNumber}
                        href={f.filingUrl}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="flex items-center justify-between gap-2 text-[11px] px-2 py-1.5 rounded-lg bg-slate-950/60 border border-white/5 hover:border-white/15 transition-colors"
                      >
                        <span className="flex items-center gap-1.5 min-w-0">
                          <span className={cn("text-[9px] font-bold px-1.5 py-0.5 rounded border shrink-0 uppercase", badgeClass)}>
                            {f.formType}
                          </span>
                          <span className="text-slate-300 truncate">{detail}</span>
                        </span>
                        <span className="text-[10px] text-slate-500 tabular-nums shrink-0">{dateLabel}</span>
                      </a>
                    );
                  })}
                </div>
              </div>
            )}
          </div>
        );
      })()}
    </section>
  );
}

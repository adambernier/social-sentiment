export interface Post {
  id: string; symbol: string; platform: string; text: string;
  timestamp: string; sentiment: string;
  scores: Record<string, number>; topic_label: string | null;
  engagement: number;
}
export interface SentimentStat { sentiment: string; count: number; }
export interface SourceHealth {
  platform: string;
  posts_1h: number;
  posts_24h: number;
  last_ingest: string | null;
  age_seconds: number | null;
  baseline_per_hour: number | null;
  status: "active" | "quiet" | "stalled" | "silent";
}
export interface TopicStat { topic_label: string | null; count: number; }
export interface LeaderboardEntry {
  symbol: string;
  post_count_4h: number;
  sentiment_index_4h: number;
  sentiment_ci_low_4h?: number | null;
  sentiment_ci_high_4h?: number | null;
  sentiment_half_width_4h?: number | null;
  sentiment_significant_4h?: boolean;
  sentiment_bound_method_4h?: "hoeffding" | "empirical_bernstein" | null;
  buzz_z: number | null;
  baseline_hourly: number;
  baseline_samples: number;
  setup_score?: number | null;
  setup_classification?: string | null;
  trailing_lead_r?: number | null;
  expected_6h_range_pct?: number | null;
  expected_6h_range_low_pct?: number | null;
  expected_6h_range_high_pct?: number | null;
  vol_regime?: "low" | "normal" | "elevated" | "extreme" | null;
  implied_6h_range_pct?: number | null;
  atm_iv_pct?: number | null;
  vol_edge_ratio?: number | null;
  vol_pricing_edge?: "cheap_iv" | "fair_iv" | "rich_iv" | null;
  vol_pricing_edge_label?: string | null;
  put_call_volume_ratio?: number | null;
  days_to_earnings?: number | null;
  has_recent_8k?: boolean | null;
  has_recent_insider_buy?: boolean | null;
}
export interface MarketQuote { timestamp: string; price: number; volume: number; market_session: string; }
export interface DeltaData { reference_price: number; latest_price: number; pct_change: number; abs_change: number; }
export interface MetricsData {
  symbol: string;
  pe_ratio: number | null; beta: number | null; avg_return_1y: number | null;
  inflation_adj_return_1y: number | null; pe_relative_sector: number | null;
  beta_relative_sector: number | null; return_relative_sector: number | null;
  updated_at: string;
}
export interface OpportunityData {
  score: number;
  classification: string;
  color: string;
  strategy: string;
  description: string;
  checklist: string[];
}
export interface CorrelationBucket {
  timestamp: string; positive: number; neutral: number; negative: number;
  priceChange: number | null; pricePct: number | null;
  futureChange: number | null; futurePct: number | null;
  isMarketOpen: boolean; sentimentIndex: number; sentimentSMA: number;
  rawPrice: number | null; buySignal: boolean | null; buyScore: number | null;
  signalQuality?: "good" | "bad" | "pending" | null;
  supportPrice?: number | null; supportPct?: number | null;
  resistancePrice?: number | null; resistancePct?: number | null;
  sentimentMACD?: number | null; sentimentSignal?: number | null; sentimentHist?: number | null;
  sentimentCiLow?: number | null; sentimentCiHigh?: number | null;
  sentimentHalfWidth?: number | null; sentimentSignificant?: boolean | null;
  sentimentBoundMethod?: "hoeffding" | "empirical_bernstein" | null;
  signalReturnPct?: number | null; signalBarrierPct?: number | null;
  signalHorizonBars?: number | null; effectiveSampleSize?: number | null;
  sentimentZScore?: number | null;
  rvol?: number | null;
  newsSentiment?: number | null;
  socialSentiment?: number | null;
  daysToEarnings?: number | null;
  trailingLeadR?: number | null;
  conformalTier?: "high_conviction" | "standard" | "abstain" | null;
  conformalThresholdPct?: number | null;
  calibratedHitProb?: number | null;
}
export interface EarningsInfo {
  reportDate: string;
  reportHour?: string | null;
  daysUntil: number;
  epsEstimate?: number | null;
  quarter?: number | null;
  fiscalYear?: number | null;
}
export interface SecFilingSummary {
  accessionNumber: string;
  formType: string;
  acceptedAt: string;
  items: string[];
  filingUrl: string;
  insiderName?: string | null;
  insiderTitle?: string | null;
  transactionCode?: string | null;
  is10b51?: boolean | null;
  dollarValue?: number | null;
}
export interface ConformalCalibrationSummary {
  alpha: number;
  windowDays: number;
  computedAt: string;
  falseAlarmCeilingPct: number | null;
  trailingBadSamples: number;
  trailingResolved: number;
  trailingGood: number;
  trailingHitRate: number | null;
  trailingWilsonLow: number | null;
  trailingWilsonHigh: number | null;
  highConvictionResolved: number;
  highConvictionGood: number;
  highConvictionHitRate: number | null;
  highConvictionWilsonLow: number | null;
  highConvictionWilsonHigh: number | null;
  currentTier?: "high_conviction" | "standard" | "abstain" | null;
  calibratedHitProb?: number | null;
  calibratedHitProbLow?: number | null;
  calibratedHitProbHigh?: number | null;
}
export interface ClosedRegion { start: string; end: string; }
export interface LagSweepValue { lag: number; r: number; }
export interface VolatilityForecast {
  expected6hRangePct: number;
  expected6hRangeLowPct?: number | null;
  expected6hRangeHighPct?: number | null;
  conformalAlpha?: number | null;
  expected6hMoveDollars: number | null;
  trailingExpected6hPct: number | null;
  volExpansionRatio: number | null;
  regime: "low" | "normal" | "elevated" | "extreme";
  regimeLabel: string;
  color: "sky" | "slate" | "amber" | "rose";
  drivers: string[];
  modelSource: string;
  implied6hRangePct?: number | null;
  atmIvPct?: number | null;
  volEdgeRatio?: number | null;
  volPricingEdge?: "cheap_iv" | "fair_iv" | "rich_iv" | null;
  volPricingEdgeLabel?: string | null;
  putCallVolumeRatio?: number | null;
  optionsExpiration?: string | null;
  optionsDteDays?: number | null;
}

export interface CorrelationData {
  data: CorrelationBucket[]; closedRegions: ClosedRegion[];
  supportPrice: number; supportPct: number; resistancePrice: number; resistancePct: number;
  maxR: number; bestLag: number; lagSweeps?: LagSweepValue[]; correlationText: string; correlationStrength: string;
  opportunity: OpportunityData | null;
  nextEarnings?: EarningsInfo | null;
  recentSecFilings?: SecFilingSummary[];
  conformalCalibration?: ConformalCalibrationSummary | null;
  volatilityForecast?: VolatilityForecast | null;
}

export interface GlobalLagRelationship {
  lag_sessions: number;
  correlation: number | null;
  beta: number | null;
  sample_count: number;
}

export interface GlobalRelationship {
  correlation: number | null;
  beta: number | null;
  selected_lag: number | null;
  sample_count: number;
  strength: "weak" | "moderate" | "strong" | null;
  lag_statistics: GlobalLagRelationship[];
}

export interface GlobalFactor {
  instrument_key: string;
  display_name: string;
  asset_class: "index" | "fx" | "commodity";
  currency: string;
  exchange: string | null;
  timezone: string;
  quote_convention: string | null;
  exposure_reason: string;
  current_price: number | null;
  current_move_pct: number | null;
  current_as_of: string | null;
  fetched_at: string | null;
  provider: string | null;
  relationship: GlobalRelationship;
}

export interface GlobalEvent {
  id: number;
  title: string;
  summary: string | null;
  canonical_url: string | null;
  source_name: string | null;
  occurred_at: string;
  provider: string;
  rule_names: string[];
  match_reasons: Record<string, unknown>[];
  next_close_move_pct: number | null;
  reaction_label: "next-close move";
}

export interface GlobalContextData {
  symbol: string;
  configured: boolean;
  horizon_sessions: 30 | 90;
  as_of: string;
  currency_orientation: string;
  disclaimer: string;
  factors: GlobalFactor[];
  events: GlobalEvent[];
  freshness: {
    latest_factor_at: string | null;
    latest_daily_at: string | null;
    latest_event_at: string | null;
    status: "fresh" | "stale" | "empty";
  };
}

export interface LedgerSliceSummary {
  totalEmitted: number;
  pending: number;
  resolved: number;
  expired: number;
  good: number;
  bad: number;
  hitRate: number | null;
  wilsonLow: number | null;
  wilsonHigh: number | null;
  avgReturnPct: number | null;
  avgExcessNqPct: number | null;
  profitFactor: number | null;
}

export interface SignalLedgerEntry {
  id: number;
  symbol: string;
  bucketHour: string;
  modelVersion: string;
  emittedAt: string;
  entryPrice: number;
  supportPrice: number | null;
  resistancePrice: number | null;
  hourlyAtr: number | null;
  score: number;
  classification: string;
  strategy: string;
  checklist: string[];
  conformalTier: "high_conviction" | "standard_buy" | "abstain";
  conformalThresholdPct: number | null;
  calibratedHitProb: number | null;
  metaProb?: number | null;
  sentimentZScore: number | null;
  rvol: number | null;
  vixPrice: number | null;
  trailingLeadR: number | null;
  daysToEarnings: number | null;
  alertSentAt: string | null;
  alertChannel: string | null;
  status: "pending" | "good" | "bad" | "expired";
  resolvedAt: string | null;
  exitPrice: number | null;
  realizedReturnPct: number | null;
  barrierPct: number | null;
  horizonBars: number;
  barsObserved: number;
  excessReturnVsFuturePct: number | null;
}

export interface EquityCurvePointView {
  ts: string;
  equity: number;
  drawdownPct: number;
  openPositions: number;
}

export interface PaperPortfolioView {
  initialEquity: number;
  finalEquity: number;
  totalReturnPct: number;
  maxDrawdownPct: number;
  tradesTaken: number;
  tradesSkippedCapacity: number;
  peakConcurrent: number;
  maxConcurrentPositions: number;
  roundTripCostBps: number;
  netProfitFactor: number | null;
  avgNetTradeReturnPct: number | null;
  equityCurve: EquityCurvePointView[];
}

export interface SignalLedgerResponse {
  enabled: boolean;
  alertsEnabled: boolean;
  alertFormat: string;
  alertMinTier: string;
  summary: LedgerSliceSummary;
  highConviction: LedgerSliceSummary;
  paperPortfolio: PaperPortfolioView;
  highConvictionPortfolio: PaperPortfolioView;
  signals: SignalLedgerEntry[];
}

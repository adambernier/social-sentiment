import { useState, useEffect, useMemo, useRef } from 'react';
import {
  Post, SentimentStat, TopicStat, LeaderboardEntry,
  MarketQuote, DeltaData, MetricsData, CorrelationData, SourceHealth
} from '../types';
import { isNewsPlatform } from '../dashboard/constants';
import {
  requestJson,
  startCompletionScheduledPolling,
  startReconnectingWebSocket,
} from './polling.mjs';

const API_BASE = '/api';
const POLL_INTERVAL_MS = 60_000;
const QUOTE_STALE_MS = 15 * 60 * 1000;

interface DashboardPayload {
  posts?: Post[];
  sentiment_stats?: SentimentStat[];
  topic_stats?: TopicStat[];
  market_data?: MarketQuote[];
  metrics_data?: MetricsData | null;
  latest_quote?: MarketQuote | null;
  primary_delta?: DeltaData | null;
  primary_future_symbol?: string | null;
  primary_future_quote?: MarketQuote | null;
  primary_future_delta?: DeltaData | null;
  primary_future_market_data?: MarketQuote[];
  vix_quote?: MarketQuote | null;
}

export function useDashboardData() {
  const [symbol, setSymbol] = useState("SMH");
  const [hours, setHours] = useState(24);
  const [platform, setPlatform] = useState("all");
  const [selectedTopic, setSelectedTopic] = useState("all");
  const [isConnected, setIsConnected] = useState(false);
  const [showSR, setShowSR] = useState(true);
  const [feedTab, setFeedTab] = useState<"social" | "news">("social");
  const [chartView, setChartView] = useState<"volume" | "sentiment">("volume");
  const [selectedHour, setSelectedHour] = useState<string | null>(null);
  const [hideExtended, setHideExtended] = useState(true);
  const [drillDownPosts, setDrillDownPosts] = useState<Post[]>([]);
  const [isDrillDownLoading, setIsDrillDownLoading] = useState(false);
  const [hasHydrated, setHasHydrated] = useState(false);
  const hasSetDefaultHoursRef = useRef(false);
  const symbolRef = useRef(symbol);
  const platformRef = useRef(platform);
  const seenPostKeysRef = useRef<Set<string>>(new Set());
  const prevSymbolRef = useRef<string | null>(null);
  const [clockNow, setClockNow] = useState(0);

  useEffect(() => {
    symbolRef.current = symbol;
  }, [symbol]);

  useEffect(() => {
    platformRef.current = platform;
  }, [platform]);
  
  // Hydrate initial symbol from `?symbol=` URL deep-link (used by Discord alerts) or localStorage
  useEffect(() => {
    const hydrateTimer = window.setTimeout(() => {
      const urlSymbol = new URLSearchParams(window.location.search)
        .get('symbol')
        ?.trim()
        .toUpperCase();
      if (urlSymbol && /^[A-Z0-9.^=-]{1,16}$/.test(urlSymbol)) {
        setSymbol(urlSymbol);
      } else {
        const savedSymbol = localStorage.getItem('social_sentiment_symbol');
        if (savedSymbol) {
          setSymbol(savedSymbol);
        }
      }
      setHasHydrated(true);
    }, 0);

    return () => window.clearTimeout(hydrateTimer);
  }, []);

  useEffect(() => {
    if (hasHydrated) {
      localStorage.setItem('social_sentiment_symbol', symbol);
    }
  }, [symbol, hasHydrated]);
  
  // States
  const [posts, setPosts] = useState<Post[]>([]);
  const [sentimentStats, setSentimentStats] = useState<SentimentStat[]>([]);
  const [topicStats, setTopicStats] = useState<TopicStat[]>([]);
  const [leaderboard, setLeaderboard] = useState<LeaderboardEntry[]>([]);
  const [sourceHealth, setSourceHealth] = useState<SourceHealth[]>([]);
  const [marketData, setMarketData] = useState<MarketQuote[]>([]);
  const [metrics, setMetrics] = useState<MetricsData | null>(null);
  
  const [hasSetDefaultHours, setHasSetDefaultHours] = useState(false);
  const [latestQuote, setLatestQuote] = useState<MarketQuote | null | undefined>(undefined);
  const [primaryDelta, setPrimaryDelta] = useState<DeltaData | null>(null);
  const [futureSymbol, setFutureSymbol] = useState<string | null>(null);
  const [futureQuote, setFutureQuote] = useState<MarketQuote | null>(null);
  const [futureDelta, setFutureDelta] = useState<DeltaData | null>(null);
  const [futureMarketData, setFutureMarketData] = useState<MarketQuote[]>([]);
  const [vixQuote, setVixQuote] = useState<MarketQuote | null>(null);
  const [correlationData, setCorrelationData] = useState<CorrelationData>({
    data: [], closedRegions: [], supportPrice: 0, supportPct: 0,
    resistancePrice: 0, resistancePct: 0, maxR: 0, bestLag: 0, lagSweeps: [],
    correlationText: "Insufficient data for correlation", correlationStrength: "weak",
    opportunity: null
  });

  const wsBase = typeof window !== 'undefined' 
    ? `${window.location.protocol === 'https:' ? 'wss:' : 'ws:'}//${window.location.host}/api` 
    : 'ws://localhost:3000/api';

  // Clear stale per-symbol state and hour drill-down when switching tickers.
  useEffect(() => {
    if (prevSymbolRef.current === null) {
      prevSymbolRef.current = symbol;
      return;
    }
    if (prevSymbolRef.current === symbol) return;
    prevSymbolRef.current = symbol;
    seenPostKeysRef.current = new Set();
    const resetTimer = window.setTimeout(() => {
      setSelectedHour(null);
      setDrillDownPosts([]);
      setPosts([]);
      setSentimentStats([]);
      setTopicStats([]);
      setMarketData([]);
      setMetrics(null);
      setLatestQuote(undefined);
      setPrimaryDelta(null);
      setFutureSymbol(null);
      setFutureQuote(null);
      setFutureDelta(null);
      setFutureMarketData([]);
      setCorrelationData({
        data: [], closedRegions: [], supportPrice: 0, supportPct: 0,
        resistancePrice: 0, resistancePct: 0, maxR: 0, bestLag: 0, lagSweeps: [],
        correlationText: "Insufficient data for correlation", correlationStrength: "weak",
        opportunity: null
      });
    }, 0);
    return () => window.clearTimeout(resetTimer);
  }, [symbol]);

  useEffect(() => {
    if (!hasHydrated) return;
    return startCompletionScheduledPolling(
      async (signal) => {
        const observedAt = Date.now();
        setClockNow(observedAt);
        const platformParam =
          platform !== 'all' ? `&platform=${encodeURIComponent(platform)}` : '';
        const data = await requestJson<DashboardPayload>(
          `${API_BASE}/stats/dashboard?symbol=${encodeURIComponent(symbol)}&hours=${hours}${platformParam}`,
          signal,
        );
        if (!data) return;

        const nextPosts = data.posts ?? [];
        const keys = new Set<string>();
        for (const p of nextPosts) {
          keys.add(`${p.platform}:${p.id}:${p.symbol}`);
        }
        seenPostKeysRef.current = keys;

        setPosts(nextPosts);
        setSentimentStats(data.sentiment_stats ?? []);
        setTopicStats(data.topic_stats ?? []);
        setMarketData(data.market_data ?? []);
        setMetrics(data.metrics_data ?? null);

        const currentLatestQuote = data.latest_quote ?? null;
        setLatestQuote(currentLatestQuote);
        setPrimaryDelta(data.primary_delta ?? null);
        setFutureSymbol(data.primary_future_symbol ?? null);
        setFutureQuote(data.primary_future_quote ?? null);
        setFutureDelta(data.primary_future_delta ?? null);
        setFutureMarketData(data.primary_future_market_data ?? []);
        setVixQuote(data.vix_quote ?? null);

        if (!hasSetDefaultHoursRef.current) {
          hasSetDefaultHoursRef.current = true;
          setHasSetDefaultHours(true);

          const quoteIsStale = currentLatestQuote
            ? observedAt - new Date(currentLatestQuote.timestamp).getTime() >= QUOTE_STALE_MS
            : false;
          if (
            currentLatestQuote &&
            (currentLatestQuote.market_session !== 'regular' || quoteIsStale)
          ) {
            setHours(168);
          }
        }
      },
      {
        intervalMs: POLL_INTERVAL_MS,
        onError: (error) => console.error('Failed to fetch dashboard data', error),
      },
    );
  }, [symbol, hours, platform, hasHydrated]);

  useEffect(() => {
    if (!hasHydrated) return;
    return startCompletionScheduledPolling(
      async (signal) => {
        const platformParam =
          platform !== 'all' ? `&platform=${encodeURIComponent(platform)}` : '';
        const topicParam = selectedTopic !== 'all'
          ? `&topic=${encodeURIComponent(selectedTopic)}`
          : '';
        const data = await requestJson<CorrelationData>(
          `${API_BASE}/stats/correlation?symbol=${encodeURIComponent(symbol)}&hours=${hours}${platformParam}${topicParam}`,
          signal,
        );
        if (data) {
          setCorrelationData(data);
        }
      },
      {
        intervalMs: POLL_INTERVAL_MS,
        onError: (error) => console.error('Failed to fetch correlation data', error),
      },
    );
  }, [symbol, hours, platform, selectedTopic, hasHydrated]);

  useEffect(() => {
    return startCompletionScheduledPolling(
      async (signal) => {
        const [leaderboardResult, sourcesResult] = await Promise.allSettled([
          requestJson<LeaderboardEntry[]>(`${API_BASE}/stats/leaderboard`, signal),
          requestJson<SourceHealth[]>(`${API_BASE}/stats/sources`, signal),
        ]);
        if (signal.aborted) return;

        if (leaderboardResult.status === 'fulfilled') {
          const currentLeaderboard = leaderboardResult.value;
          if (currentLeaderboard) {
            setLeaderboard(currentLeaderboard);

            // Auto-switch away from the default if it is not currently active.
            if (currentLeaderboard.length > 0) {
              setSymbol((currentSymbol) => {
                const symbolExists = currentLeaderboard.some(
                  (entry) => entry.symbol === currentSymbol,
                );
                return currentSymbol === 'SMH' && !symbolExists
                  ? currentLeaderboard[0].symbol
                  : currentSymbol;
              });
            }
          }
        } else {
          console.error('Failed to fetch leaderboard data', leaderboardResult.reason);
        }

        if (sourcesResult.status === 'fulfilled') {
          if (sourcesResult.value) {
            setSourceHealth(sourcesResult.value);
          }
        } else {
          console.error('Failed to fetch source health data', sourcesResult.reason);
        }
      },
      {
        intervalMs: POLL_INTERVAL_MS,
        onError: (error) => console.error('Failed to fetch global dashboard data', error),
      },
    );
  }, []);

  useEffect(() => {
    return startReconnectingWebSocket(`${wsBase}/stats/stream`, {
      onOpen: () => setIsConnected(true),
      onClose: () => setIsConnected(false),
      onMessage: (event) => {
        try {
          const newPost: Post = JSON.parse(event.data);
          const activeSymbol = symbolRef.current;
          const activePlatform = platformRef.current;
          if (
            newPost.symbol === activeSymbol &&
            (activePlatform === 'all' || newPost.platform === activePlatform)
          ) {
            const postKey = `${newPost.platform}:${newPost.id}:${newPost.symbol}`;
            if (seenPostKeysRef.current.has(postKey)) {
              return;
            }
            seenPostKeysRef.current.add(postKey);
            setPosts((prev) => [newPost, ...prev].slice(0, 500));
            setSentimentStats((prev) => {
              const exists = prev.find((s) => s.sentiment === newPost.sentiment);
              if (exists) {
                return prev.map((s) =>
                  s.sentiment === newPost.sentiment ? { ...s, count: s.count + 1 } : s,
                );
              }
              return [...prev, { sentiment: newPost.sentiment, count: 1 }];
            });
            if (newPost.topic_label) {
              setTopicStats((prev) => {
                const exists = prev.find((t) => t.topic_label === newPost.topic_label);
                if (exists) {
                  return prev.map((t) =>
                    t.topic_label === newPost.topic_label ? { ...t, count: t.count + 1 } : t,
                  );
                }
                return [...prev, { topic_label: newPost.topic_label, count: 1 }];
              });
            }
          }
        } catch (error) {
          console.error('Failed to process dashboard stream message', error);
        }
      },
    });
  }, [wsBase]);

  useEffect(() => {
    if (!selectedHour) {
      const resetTimer = window.setTimeout(() => {
        setDrillDownPosts([]);
        setIsDrillDownLoading(false);
      }, 0);
      return () => window.clearTimeout(resetTimer);
    }

    const controller = new AbortController();
    const fetchDrillDown = async () => {
      setIsDrillDownLoading(true);
      try {
        const platformParam =
          platform !== 'all' ? `&platform=${encodeURIComponent(platform)}` : '';
        const topicParam = selectedTopic !== 'all' ? `&topic=${encodeURIComponent(selectedTopic)}` : '';
        const data = await requestJson<Post[]>(
          `${API_BASE}/stats/posts?symbol=${encodeURIComponent(symbol)}&hour=${encodeURIComponent(selectedHour)}&limit=200${platformParam}${topicParam}`,
          controller.signal,
        );
        if (data) {
          setDrillDownPosts(data);
        }
      } catch (error) {
        if (!controller.signal.aborted) {
          console.error('Failed to fetch drill-down posts', error);
        }
      } finally {
        if (!controller.signal.aborted) {
          setIsDrillDownLoading(false);
        }
      }
    };
    void fetchDrillDown();

    return () => controller.abort();
  }, [symbol, selectedHour, platform, selectedTopic]);

  const latestQuoteFresh = latestQuote 
    ? clockNow - new Date(latestQuote.timestamp).getTime() < QUOTE_STALE_MS
    : false;

  const totalMentions = sentimentStats.reduce((sum, s) => sum + s.count, 0);
  const bullishCount = sentimentStats.find(s => s.sentiment === "positive")?.count || 0;
  const bearishCount = sentimentStats.find(s => s.sentiment === "negative")?.count || 0;
  const neutralCount = sentimentStats.find(s => s.sentiment === "neutral")?.count || Math.max(0, totalMentions - bullishCount - bearishCount);
  
  const bullishPct = totalMentions ? Math.round((bullishCount / totalMentions) * 100) : 0;
  const bearishPct = totalMentions ? Math.round((bearishCount / totalMentions) * 100) : 0;
  const neutralPct = totalMentions ? Math.max(0, 100 - bullishPct - bearishPct) : 0;
  
  // Override a stale 'regular' (weekend/holiday/stopped producer) to 'closed' so
  // the badge reflects whether the market is open *now*, not at the last quote.
  const marketSession =
    latestQuote?.market_session === "regular" && !latestQuoteFresh
      ? "closed"
      : latestQuote?.market_session || "closed";

  const divergenceStatus = useMemo(() => {
    const socialPosts = posts.filter(p => !isNewsPlatform(p.platform));
    const newsPosts = posts.filter(p => isNewsPlatform(p.platform));

    if (socialPosts.length < 5 || newsPosts.length < 2) {
      return { label: "Aligned", color: "text-slate-400" };
    }

    const getScore = (sentiment: string) => {
      if (sentiment === 'positive') return 1;
      if (sentiment === 'negative') return -1;
      return 0;
    };

    const socialScore = socialPosts.reduce((sum, p) => sum + getScore(p.sentiment), 0) / socialPosts.length;
    const newsScore = newsPosts.reduce((sum, p) => sum + getScore(p.sentiment), 0) / newsPosts.length;

    const diff = socialScore - newsScore;
    if (diff > 0.15) {
      return { label: "Retail Lead", color: "text-emerald-400" };
    } else if (diff < -0.15) {
      return { label: "Inst. Lead", color: "text-blue-400" };
    } else {
      return { label: "Aligned", color: "text-slate-400" };
    }
  }, [posts]);

  const vixRegime = useMemo(() => {
    if (!vixQuote || !vixQuote.price) {
      return { label: "N/A", color: "text-slate-400" };
    }
    const val = vixQuote.price;
    if (val < 18) {
      return { label: `${val.toFixed(1)} Low`, color: "text-sky-400" };
    } else if (val <= 25) {
      return { label: `${val.toFixed(1)} Norm`, color: "text-emerald-400" };
    } else if (val <= 30) {
      return { label: `${val.toFixed(1)} Elev`, color: "text-amber-400" };
    } else {
      return { label: `${val.toFixed(1)} High`, color: "text-rose-400" };
    }
  }, [vixQuote]);

  const topicFilteredPosts = useMemo(() => {
    const sourcePosts = selectedHour ? drillDownPosts : posts;
    if (selectedTopic === "all") return sourcePosts;
    if (selectedTopic === "General / Outlier") {
      return sourcePosts.filter(p => p.topic_label === "General / Outlier" || !p.topic_label);
    }
    return sourcePosts.filter(p => p.topic_label === selectedTopic);
  }, [posts, drillDownPosts, selectedHour, selectedTopic]);

  const socialFeedCount = useMemo(
    () => topicFilteredPosts.filter(p => !isNewsPlatform(p.platform)).length,
    [topicFilteredPosts]
  );

  const newsFeedCount = useMemo(
    () => topicFilteredPosts.filter(p => isNewsPlatform(p.platform)).length,
    [topicFilteredPosts]
  );

  const filteredFeedPosts = useMemo(() => {
    return topicFilteredPosts.filter(p => feedTab === 'news' ? isNewsPlatform(p.platform) : !isNewsPlatform(p.platform));
  }, [topicFilteredPosts, feedTab]);

  const totalTopicCount = topicStats.reduce((sum, t) => sum + t.count, 0);
  const sortedTopics = useMemo(() => {
    return [...topicStats].sort((a, b) => b.count - a.count);
  }, [topicStats]);

  return {
    state: {
      symbol, hours, platform, selectedTopic, isConnected, showSR, feedTab, chartView,
      posts, sentimentStats, topicStats, leaderboard, sourceHealth, marketData, metrics,
      latestQuote, primaryDelta, futureSymbol, futureQuote, futureDelta, futureMarketData,
      vixQuote, correlationData, selectedHour, isDrillDownLoading, hasHydrated, hasSetDefaultHours, hideExtended
    },
    setters: {
      setSymbol, setHours, setPlatform, setSelectedTopic, setShowSR, setFeedTab, setChartView, setSelectedHour, setHideExtended
    },
    computed: {
      totalMentions, bullishCount, bearishCount, neutralCount, bullishPct, bearishPct, neutralPct,
      marketSession, divergenceStatus, vixRegime, filteredFeedPosts,
      socialFeedCount, newsFeedCount, totalTopicCount, sortedTopics
    }
  };
}

export type DashboardDataProps = ReturnType<typeof useDashboardData>;

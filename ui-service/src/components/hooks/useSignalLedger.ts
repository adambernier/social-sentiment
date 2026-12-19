import { useEffect, useState } from "react";
import type { SignalLedgerResponse } from "../types";
import { startCompletionScheduledPolling } from "./polling.mjs";

const API_BASE = "/api";
const POLL_INTERVAL_MS = 60_000;

export type LedgerTierFilter = "all" | "high_conviction";
export type LedgerStatusFilter = "all" | "pending" | "good" | "bad";
type LedgerLoadStatus = "loading" | "ready" | "error";

interface UseSignalLedgerOptions {
  symbolFilter: string | null;
  tierFilter: LedgerTierFilter;
  statusFilter: LedgerStatusFilter;
  limit?: number;
}

interface LedgerSnapshot {
  data: SignalLedgerResponse | null;
  status: LedgerLoadStatus;
  error: string | null;
}

export function useSignalLedger({
  symbolFilter,
  tierFilter,
  statusFilter,
  limit = 50,
}: UseSignalLedgerOptions) {
  const [retryKey, setRetryKey] = useState(0);
  const [snapshot, setSnapshot] = useState<LedgerSnapshot>({
    data: null,
    status: "loading",
    error: null,
  });

  useEffect(() => {
    const params = new URLSearchParams({ limit: String(limit) });
    if (symbolFilter) params.set("symbol", symbolFilter);
    if (tierFilter !== "all") params.set("tier", tierFilter);
    if (statusFilter !== "all") params.set("status", statusFilter);

    return startCompletionScheduledPolling(
      async (signal) => {
        const response = await fetch(
          `${API_BASE}/stats/signal-ledger?${params.toString()}`,
          { signal },
        );
        if (signal.aborted) return;
        if (!response.ok) {
          throw new Error(`Signal ledger request failed (${response.status})`);
        }
        const data = (await response.json()) as SignalLedgerResponse;
        if (signal.aborted) return;
        setSnapshot({ data, status: "ready", error: null });
      },
      {
        intervalMs: POLL_INTERVAL_MS,
        onError: (error) => {
          setSnapshot((current) => ({
            data: current.data,
            status: "error",
            error:
              error instanceof Error
                ? error.message
                : "Signal ledger is unavailable",
          }));
        },
      },
    );
  }, [symbolFilter, tierFilter, statusFilter, limit, retryKey]);

  return {
    data: snapshot.data,
    status: snapshot.status,
    error: snapshot.error,
    retry: () => setRetryKey((value) => value + 1),
  };
}

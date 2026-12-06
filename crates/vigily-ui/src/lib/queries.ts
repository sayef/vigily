import { useQuery } from "@tanstack/react-query";
import { api, promptApi } from "@/lib/api";

/** Repository metadata: counts, experiments, metric and parameter keys. Polled while runs are live. */
export function useMeta() {
  return useQuery({
    queryKey: ["meta"],
    queryFn: ({ signal }) => api.meta(signal),
    refetchInterval: (q) => (q.state.data?.running ? 5_000 : 30_000),
  });
}

/** Every prompt with its last verdict and link counts: the Prompts page, the sidebar count, the palette. */
export function usePrompts() {
  return useQuery({ queryKey: ["prompts"], queryFn: ({ signal }) => promptApi.list(signal), refetchInterval: 60_000 });
}

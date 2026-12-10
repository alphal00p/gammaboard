import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { usePanelSource } from "./usePanelSource";

const selectPanelResponse = {
  source_id: "source",
  panels: [
    {
      panel_id: "mode",
      kind: "select",
      label: "Mode",
      history: "none",
      state: {
        kind: "select",
        default_value: "relative",
        options: [
          { value: "relative", label: "Relative" },
          { value: "log", label: "Log" },
        ],
      },
    },
  ],
  updates: [],
  poll_after_ms: null,
};

describe("usePanelSource", () => {
  beforeEach(() => localStorage.clear());
  test("shows fetching without clearing existing panels and ignores an aborted refresh", async () => {
    let finish;
    const fetchPanels = vi.fn().mockResolvedValueOnce(selectPanelResponse)
      .mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
    const { result, rerender } = renderHook(({ fetchPanels, refreshKey }) => usePanelSource({ fetchPanels, refreshKey }),
      { initialProps: { fetchPanels, refreshKey: 0 } });
    await waitFor(() => expect(result.current.panelSpecs).toHaveLength(1));
    expect(result.current.isLoading).toBe(false);
    rerender({ fetchPanels, refreshKey: 1 });
    await waitFor(() => expect(result.current.isFetching).toBe(true));
    expect(result.current.panelSpecs).toHaveLength(1);
    const next = vi.fn().mockResolvedValue({ source_id: "new", panels: [], updates: [], poll_after_ms: null });
    rerender({ fetchPanels: next, refreshKey: 1 });
    await waitFor(() => expect(result.current.sourceId).toBe("new"));
    await act(async () => finish(selectPanelResponse));
    expect(result.current.sourceId).toBe("new");
    expect(result.current.panelSpecs).toEqual([]);
    expect(result.current.isLoading).toBe(false);
    expect(result.current.isFetching).toBe(false);
  });
  test("a task state change refreshes a source whose polling had stopped", async () => {
    const fetchPanels = vi.fn(async () => selectPanelResponse);
    const { rerender } = renderHook(({ refreshKey }) => usePanelSource({ fetchPanels, refreshKey }),
      { initialProps: { refreshKey: "pending" } });
    await waitFor(() => expect(fetchPanels).toHaveBeenCalledOnce());
    rerender({ refreshKey: "active" });
    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(2));
  });
  test("refetches after applying stored panel values for a new source", async () => {
    window.localStorage.setItem(
      "gammaboard.panel-values.v1.source",
      JSON.stringify({
        mode: "log",
      }),
    );
    const fetchPanels = vi.fn(async () => selectPanelResponse);

    renderHook(() =>
      usePanelSource({
        enabled: true,
        pollMs: 60_000,
        fetchPanels,
        useCursor: true,
      }),
    );

    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(2));
    expect(fetchPanels.mock.calls[0][0].panelState).toEqual({});
    expect(fetchPanels.mock.calls[1][0].panelState).toMatchObject({ mode: "log" });
  });

  test("sends changed panel values with immediate triggered poll", async () => {
    const fetchPanels = vi.fn(async () => selectPanelResponse);

    const { result } = renderHook(() =>
      usePanelSource({
        enabled: true,
        pollMs: 60_000,
        fetchPanels,
        useCursor: true,
      }),
    );

    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(1));

    act(() => {
      result.current.setPanelValue("mode", "log");
    });

    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(2));
    expect(fetchPanels.mock.calls[1][0].panelState).toMatchObject({ mode: "log" });
  });

  test("clears panels when a complete response becomes empty", async () => {
    const fetchPanels = vi
      .fn()
      .mockResolvedValueOnce({
        source_id: "source",
        panels: [{ panel_id: "summary", kind: "key_value", label: "Summary", history: "none" }],
        updates: [],
        poll_after_ms: 1,
      })
      .mockResolvedValue({
        source_id: "source",
        panels: [],
        updates: [],
        reset_required: true,
        poll_after_ms: null,
      });

    const { result } = renderHook(() =>
      usePanelSource({
        enabled: true,
        pollMs: 60_000,
        fetchPanels,
        useCursor: false,
      }),
    );

    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(result.current.panelSpecs).toEqual([]));
  });

  test("retains panel specs and state when an incremental cursor response has no updates", async () => {
    const panelSpec = {
      panel_id: "controller_children",
      kind: "table",
      label: "Sub-runs",
      history: "none",
    };
    const childTable = {
      panel_id: "controller_children",
      kind: "table",
      columns: ["run", "status"],
      rows: [[42, "completed"]],
    };
    const fetchPanels = vi
      .fn()
      .mockResolvedValueOnce({
        source_id: "task:1",
        panels: [panelSpec],
        updates: [{ mode: "replace", panel: childTable }],
        cursor: "8:0",
        poll_after_ms: 1,
      })
      .mockResolvedValue({
        source_id: "task:1",
        panels: [],
        updates: [],
        cursor: "8:0",
        poll_after_ms: null,
      });

    const { result } = renderHook(() =>
      usePanelSource({
        enabled: true,
        pollMs: 60_000,
        fetchPanels,
        useCursor: true,
      }),
    );

    await waitFor(() => expect(fetchPanels).toHaveBeenCalledTimes(2));
    expect(result.current.panelSpecs).toEqual([panelSpec]);
    expect(result.current.panelStates).toEqual([childTable]);
  });
});

test('unchanged PDF grids survive full refreshes with changing progress, but changed densities replace them',async()=>{
  const pdf={panel_id:'pdf',kind:'pdf_comparison',geometry:{kind:'line'},data:{processed:2,integrand_values:[-1,2],pdf_values:[1,3],reference:{value:2},strata:null}};
  let progress=0;
  const fetchPanels=vi.fn(async()=>({source_id:'pdf-refresh',panels:[],updates:[
    {mode:'replace',panel:structuredClone(pdf)},
    {mode:'replace',panel:{panel_id:'progress',kind:'progress',current:++progress}},
  ],poll_after_ms:null}));
  const {result,rerender}=renderHook(({refreshKey})=>usePanelSource({fetchPanels,refreshKey,useCursor:false}),{initialProps:{refreshKey:0}});
  await waitFor(()=>expect(result.current.panelStates).toHaveLength(2));
  const first=result.current.panelStates[0];
  rerender({refreshKey:1});
  await waitFor(()=>expect(result.current.panelStates[1].current).toBe(2));
  expect(result.current.panelStates[0]).toBe(first);
  pdf.data.pdf_values[1]=4;
  rerender({refreshKey:2});
  await waitFor(()=>expect(result.current.panelStates[0].data.pdf_values[1]).toBe(4));
  expect(result.current.panelStates[0]).not.toBe(first);
});

test("an explicit null cursor resets incremental history and discarded responses cannot restore panels", async () => {
  const { clearResourceCache, readResourceCache } = await import("../services/resourceCache");
  const requests = [];
  const fetchPanels = vi.fn((request) => new Promise((resolve) => requests.push({ request, resolve })));
  // The source counts as already seeded, so the 1 ms seeded-values refresh cannot race the rerenders below.
  const { result, rerender } = renderHook(({ refreshKey }) => usePanelSource({ fetchPanels, refreshKey, cacheKey: "cursor-reset", initialSourceId: "source" }),
    { initialProps: { refreshKey: 0 } });
  await act(async () => requests[0].resolve({ ...selectPanelResponse, cursor: "old" }));
  rerender({ refreshKey: 1 });
  expect(requests[1].request.cursor).toBe("old");
  await act(async () => requests[1].resolve({ ...selectPanelResponse, reset_required: true, cursor: null }));
  rerender({ refreshKey: 2 });
  expect(requests[2].request.cursor).toBeNull();
  act(() => clearResourceCache());
  expect(result.current.panelSpecs).toEqual([]);
  await act(async () => requests[2].resolve(selectPanelResponse));
  expect(readResourceCache("cursor-reset")).toBeNull();
  expect(result.current.panelSpecs).toEqual([]);
  await act(async () => requests[3].resolve({ ...selectPanelResponse, source_id: "fresh" }));
  expect(result.current.sourceId).toBe("fresh");
});

import { describe, it, expect, vi, afterEach } from "vitest";
import { thumbUrl, listSets, listImages } from "./api";

function mockFetch(response: { ok: boolean; status?: number; json?: () => unknown }) {
  const fn = vi.fn().mockResolvedValue({
    ok: response.ok,
    status: response.status ?? (response.ok ? 200 : 400),
    json: response.json ?? (async () => ({})),
  });
  vi.stubGlobal("fetch", fn);
  return fn;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("thumbUrl", () => {
  it("encodes the path and width", () => {
    const u = thumbUrl("C:\\x\\a b.jpg", 256);
    expect(u).toBe(`/api/thumb?path=${encodeURIComponent("C:\\x\\a b.jpg")}&w=256`);
  });
});

describe("listSets", () => {
  it("returns the sets from a successful response", async () => {
    const sets = [{ name: "jan_brady", path: "C:\\w\\bow-images\\jan_brady", count: 25 }];
    const fetchMock = mockFetch({ ok: true, json: async () => ({ sets }) });
    expect(await listSets()).toEqual(sets);
    expect(fetchMock).toHaveBeenCalledWith("/api/sets");
  });

  it("returns an empty list when the request fails", async () => {
    mockFetch({ ok: false, status: 500 });
    expect(await listSets()).toEqual([]);
  });
});

describe("listImages", () => {
  it("asks for the folder it was given", async () => {
    const fetchMock = mockFetch({ ok: true, json: async () => ({ images: [] }) });
    await listImages("C:\\w\\set\\1");
    expect(fetchMock).toHaveBeenCalledWith(`/api/images?dir=${encodeURIComponent("C:\\w\\set\\1")}`);
  });
});

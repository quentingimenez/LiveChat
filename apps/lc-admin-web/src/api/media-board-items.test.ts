// Pagination contract of GET /admin/api/guilds/{id}/media-board/items: the
// console must walk every cursor page (the server pages at 50 by default), turn
// an opaque cursor into an encoded query value, and never spin on a broken
// server that repeats a cursor or loops between cursors.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getMediaBoardItems } from './client';

function mockResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

function page(ids: string[], nextCursor: string | null, total: number | null = null) {
  return {
    items: ids.map((id) => ({ id })),
    nextCursor,
    total,
    limit: 200,
  };
}

function requestUrl(call: unknown[]): URL {
  return new URL(String(call[0]), 'http://console.test');
}

let fetchMock: ReturnType<typeof vi.fn>;

beforeEach(() => {
  fetchMock = vi.fn();
  vi.stubGlobal('fetch', fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('getMediaBoardItems pagination', () => {
  it('walks every cursor page and returns each item once, in order', async () => {
    fetchMock
      .mockResolvedValueOnce(mockResponse(page(['a', 'b'], 'cursor-2', 5)))
      .mockResolvedValueOnce(mockResponse(page(['c', 'a'], 'cursor-3', null)))
      .mockResolvedValueOnce(mockResponse(page(['d'], null, null)));

    const result = await getMediaBoardItems('42');

    expect(result.items.map((item) => item.id)).toEqual(['a', 'b', 'c', 'd']);
    expect(result.nextCursor).toBeNull();
    expect(result.total).toBe(5);
    expect(result.limit).toBe(200);
    expect(fetchMock).toHaveBeenCalledTimes(3);

    const urls = fetchMock.mock.calls.map((call) => requestUrl(call));
    expect(urls.map((url) => url.pathname)).toEqual([
      '/admin/api/guilds/42/media-board/items',
      '/admin/api/guilds/42/media-board/items',
      '/admin/api/guilds/42/media-board/items',
    ]);
    expect(urls.map((url) => url.searchParams.get('limit'))).toEqual(['200', '200', '200']);
    expect(urls.map((url) => url.searchParams.get('cursor'))).toEqual([null, 'cursor-2', 'cursor-3']);
  });

  it('URL-encodes an opaque cursor', async () => {
    const cursor = 'a+/=&b';
    fetchMock
      .mockResolvedValueOnce(mockResponse(page(['a'], cursor, 2)))
      .mockResolvedValueOnce(mockResponse(page(['b'], null, null)));

    await getMediaBoardItems('42');

    const raw = String(fetchMock.mock.calls[1][0]);
    expect(raw).toContain('cursor=a%2B%2F%3D%26b');
    expect(requestUrl(fetchMock.mock.calls[1]).searchParams.get('cursor')).toBe(cursor);
  });

  it('rejects when the server repeats a cursor', async () => {
    fetchMock
      .mockResolvedValueOnce(mockResponse(page(['a'], 'stuck', 2)))
      .mockResolvedValueOnce(mockResponse(page(['b'], 'stuck', null)));

    await expect(getMediaBoardItems('42')).rejects.toThrow(/curseur/);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('stops and rejects when the signal is aborted during the walk', async () => {
    const controller = new AbortController();
    fetchMock.mockImplementationOnce(async () => {
      controller.abort();
      return mockResponse(page(['a'], 'next-page', 2));
    });

    await expect(getMediaBoardItems('42', controller.signal)).rejects.toMatchObject({
      name: 'AbortError',
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('passes the signal and GET to every page request', async () => {
    const controller = new AbortController();
    fetchMock
      .mockResolvedValueOnce(mockResponse(page(['a'], 'next-page', 2)))
      .mockResolvedValueOnce(mockResponse(page(['b'], null)));

    await getMediaBoardItems('42', controller.signal);
    for (const call of fetchMock.mock.calls) {
      const init = call[1] as RequestInit;
      expect(init.method).toBe('GET');
      expect(init.signal).toBe(controller.signal);
    }
  });

  it('rejects without a request when the signal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort();

    await expect(getMediaBoardItems('42', controller.signal)).rejects.toMatchObject({
      name: 'AbortError',
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('makes one request when the first page is also the last', async () => {
    fetchMock.mockResolvedValueOnce(mockResponse(page(['only'], null, 1)));

    const result = await getMediaBoardItems('42');

    expect(result.items.map((item) => item.id)).toEqual(['only']);
    expect(result).toMatchObject({ nextCursor: null, total: 1, limit: 200 });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const url = requestUrl(fetchMock.mock.calls[0]);
    expect(url.searchParams.get('limit')).toBe('200');
    expect(url.searchParams.has('cursor')).toBe(false);
  });
});

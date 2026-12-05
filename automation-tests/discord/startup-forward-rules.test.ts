import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterEach, describe, expect, it, vi } from "vitest";
import { PlatformConfigProvider } from "@product/platform-config-provider.js";

const directories: string[] = [];
const controllers: AbortController[] = [];
const operations: Promise<unknown>[] = [];

async function fixture(fetcher: typeof fetch) {
  const directory = await mkdtemp(join(tmpdir(), "al1s-discord-startup-"));
  directories.push(directory);
  const credentialPath = join(directory, "credential");
  await writeFile(credentialPath, "test-worker.test-secret\n", "utf8");
  const controller = new AbortController();
  controllers.push(controller);
  return {
    controller,
    provider: new PlatformConfigProvider({
      baseUrl: "http://platform.invalid:8000",
      credentialPath,
      stateDirectory: directory,
      fetcher,
    }),
  };
}

function outcome<T>(promise: Promise<T>) {
  const result = promise.then(
    value => ({ ok: true as const, value }),
    error => ({ ok: false as const, error }),
  );
  operations.push(result);
  return result;
}

afterEach(async () => {
  controllers.splice(0).forEach(controller => controller.abort());
  await Promise.allSettled(operations.splice(0));
  await Promise.all(directories.splice(0).map(directory => rm(directory, { recursive: true, force: true })));
});

describe("initial Discord rule loading", () => {
  it("keeps startup pending through repeated 503 responses until the real snapshot arrives", async () => {
    let attempts = 0;
    const fetcher = vi.fn(async () => ++attempts <= 3
      ? new Response(null, { status: 503 })
      : Response.json({ items: [] })) as unknown as typeof fetch;
    const { provider, controller } = await fixture(fetcher);
    let settled = false;
    const result = outcome(provider.loadForwardRules(controller.signal, true)).then(value => {
      settled = true;
      return value;
    });
    await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
    expect(settled).toBe(false);
    expect(await result).toEqual({ ok: true, value: [] });
    expect(fetcher).toHaveBeenCalledTimes(4);
  }, 15_000);

  it.each([
    new TypeError("fetch failed"),
    new DOMException("request timed out", "TimeoutError"),
  ])("retries a transient request failure without treating it as an empty rule set", async error => {
    const fetcher = vi.fn().mockRejectedValueOnce(error)
      .mockResolvedValueOnce(Response.json({ items: [] })) as unknown as typeof fetch;
    const { provider, controller } = await fixture(fetcher);
    expect(await outcome(provider.loadForwardRules(controller.signal, true)))
      .toEqual({ ok: true, value: [] });
    expect(fetcher).toHaveBeenCalledTimes(2);
  });

  it("cancels a pending retry promptly without another request", async () => {
    const fetcher = vi.fn(async () => new Response(null, { status: 503 })) as unknown as typeof fetch;
    const { provider, controller } = await fixture(fetcher);
    const result = outcome(provider.loadForwardRules(controller.signal, true));
    await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
    controller.abort();
    const cancelled = await result;
    expect(cancelled.ok).toBe(false);
    if (!cancelled.ok) expect(cancelled.error.name).toBe("AbortError");
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it.each([401, 403])("does not retry HTTP %s authentication or permission failures", async status => {
    const fetcher = vi.fn(async () => new Response(null, { status })) as unknown as typeof fetch;
    const { provider, controller } = await fixture(fetcher);
    await expect(provider.loadForwardRules(controller.signal, true))
      .rejects.toThrow(`Forward rules unavailable: ${status}`);
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it("rejects a malformed successful response without retrying or accepting empty rules", async () => {
    const fetcher = vi.fn(async () => Response.json({ items: "invalid" })) as unknown as typeof fetch;
    const { provider, controller } = await fixture(fetcher);
    await expect(provider.loadForwardRules(controller.signal, true)).rejects.toThrow();
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it("keeps ordinary rule refreshes as a single attempt", async () => {
    const fetcher = vi.fn(async () => new Response(null, { status: 503 })) as unknown as typeof fetch;
    const { provider } = await fixture(fetcher);
    await expect(provider.loadForwardRules()).rejects.toThrow("Forward rules unavailable: 503");
    expect(fetcher).toHaveBeenCalledTimes(1);
  });
});

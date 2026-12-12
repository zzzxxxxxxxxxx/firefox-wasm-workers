export type AssetProgress = (loaded: number, total?: number) => void;

interface AssetPartsManifest {
  size: number;
  version: string;
  parts: string[];
}

const ASSET_CACHE_PREFIX = "firefox-wasm-assets-";

function assetCacheScope(partsUrl: string): string {
  const filename = new URL(partsUrl).pathname.split("/").pop() || "asset";
  return filename.replace(/\.parts\.json$/, "");
}

async function cachedAsset(url: string, cacheName: string): Promise<Response> {
  if (!("caches" in globalThis)) {
    return fetch(url, { cache: "default" });
  }

  const cache = await caches.open(cacheName);
  const cached = await cache.match(url);
  if (cached) return cached;

  const response = await fetch(url, { cache: "default" });
  if (response.ok) {
    void cache.put(url, response.clone()).catch(() => {
      // Cache quota failures must not prevent the live download.
    });
  }
  return response;
}

async function removeStaleAssetCaches(scope: string, version: string): Promise<void> {
  if (!("caches" in globalThis)) return;
  const prefix = `${ASSET_CACHE_PREFIX}${scope}-`;
  const keep = `${prefix}${version}`;
  const keys = await caches.keys();
  await Promise.all(
    keys
      .filter((key) => key.startsWith(prefix) && key !== keep)
      .map((key) => caches.delete(key)),
  );
}

function trackedStream(
  readable: ReadableStream<Uint8Array>,
  total: number | undefined,
  progress?: AssetProgress,
): ReadableStream<Uint8Array> {
  let loaded = 0;
  const reader = readable.getReader();
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      const { done, value } = await reader.read();
      if (done) {
        controller.close();
        return;
      }
      loaded += value.byteLength;
      progress?.(loaded, total);
      controller.enqueue(value);
    },
    async cancel(reason) {
      await reader.cancel(reason);
    },
  });
}

async function singleAssetStream(
  url: string,
  progress?: AssetProgress,
): Promise<ReadableStream<Uint8Array>> {
  const response = await fetch(url, { cache: "default" });
  if (!response.ok || !response.body) {
    throw new Error(`asset fetch failed (${response.status}) for ${url}`);
  }
  const total = Number(response.headers.get("Content-Length")) || undefined;
  return trackedStream(response.body, total, progress);
}

async function partsAssetStream(
  partsUrl: string,
  manifest: AssetPartsManifest,
  cacheName: string,
  progress?: AssetProgress,
): Promise<ReadableStream<Uint8Array>> {
  let partIndex = 0;
  let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  let loaded = 0;

  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      for (;;) {
        if (!reader) {
          if (partIndex >= manifest.parts.length) {
            if (loaded !== manifest.size) {
              controller.error(
                new Error(`asset parts incomplete: ${loaded}/${manifest.size}`),
              );
            } else {
              controller.close();
            }
            return;
          }
          const partUrl = new URL(manifest.parts[partIndex], partsUrl);
          partUrl.searchParams.set("v", manifest.version);
          const response = await cachedAsset(partUrl.href, cacheName);
          if (!response.ok || !response.body) {
            controller.error(
              new Error(`asset part fetch failed (${response.status}) for ${partUrl}`),
            );
            return;
          }
          reader = response.body.getReader();
        }

        const { done, value } = await reader.read();
        if (done) {
          reader.releaseLock();
          reader = undefined;
          partIndex++;
          continue;
        }

        loaded += value.byteLength;
        if (loaded > manifest.size) {
          controller.error(
            new Error(`asset parts overrun declared size: ${partsUrl}`),
          );
          return;
        }
        progress?.(loaded, manifest.size);
        controller.enqueue(value);
        return;
      }
    },
    async cancel(reason) {
      if (reader) await reader.cancel(reason);
    },
  });
}

export async function fetchAssetStream(
  url: string,
  progress?: AssetProgress,
): Promise<ReadableStream<Uint8Array>> {
  const partsUrl = url + ".parts.json";
  const manifestResponse = await fetch(partsUrl, { cache: "no-store" });
  if (!manifestResponse.ok) {
    return singleAssetStream(url, progress);
  }

  const manifest = (await manifestResponse.json()) as AssetPartsManifest;
  if (
    !Number.isSafeInteger(manifest.size) ||
    manifest.size <= 0 ||
    typeof manifest.version !== "string" ||
    !manifest.version ||
    !Array.isArray(manifest.parts) ||
    manifest.parts.length === 0
  ) {
    throw new Error(`invalid asset parts manifest: ${partsUrl}`);
  }
  const scope = assetCacheScope(partsUrl);
  const cacheName = `${ASSET_CACHE_PREFIX}${scope}-${manifest.version}`;
  void removeStaleAssetCaches(scope, manifest.version).catch(() => {
    // Cache cleanup is best-effort and unrelated to serving the current build.
  });
  return partsAssetStream(partsUrl, manifest, cacheName, progress);
}

export async function fetchAssetBytes(
  url: string,
  progress?: AssetProgress,
): Promise<Uint8Array> {
  const stream = await fetchAssetStream(url, progress);
  return new Uint8Array(await new Response(stream).arrayBuffer());
}

export async function fetchAssetBlob(
  url: string,
  progress?: AssetProgress,
): Promise<Blob> {
  const stream = await fetchAssetStream(url, progress);
  return new Response(stream).blob();
}

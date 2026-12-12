export type AssetProgress = (loaded: number, total?: number) => void;

interface AssetPartsManifest {
  size: number;
  parts: string[];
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
  const response = await fetch(url, { cache: "no-store" });
  if (!response.ok || !response.body) {
    throw new Error(`asset fetch failed (${response.status}) for ${url}`);
  }
  const total = Number(response.headers.get("Content-Length")) || undefined;
  return trackedStream(response.body, total, progress);
}

async function partsAssetStream(
  partsUrl: string,
  manifest: AssetPartsManifest,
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
          const partUrl = new URL(manifest.parts[partIndex], partsUrl).href;
          const response = await fetch(partUrl, { cache: "no-store" });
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
    !Array.isArray(manifest.parts) ||
    manifest.parts.length === 0
  ) {
    throw new Error(`invalid asset parts manifest: ${partsUrl}`);
  }
  return partsAssetStream(partsUrl, manifest, progress);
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

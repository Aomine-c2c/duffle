/**
 * Duffle WASM kernel loader.
 *
 * Loads /duffle_wasm.wasm (built from packages/duffle-wasm, raw C ABI) and
 * exposes typed helpers. Every helper resolves to `null` when the wasm module
 * is unavailable so callers can fall back to the JS implementation — the UI
 * stays identical either way.
 */

export interface InventorySummary {
  total_units: number;
  item_types: number;
  low_stock: number;
  by_category: Record<string, number>;
}

interface DuffleWasmExports {
  memory: WebAssembly.Memory;
  duffle_alloc: (len: number) => number;
  duffle_dealloc: (ptr: number, len: number) => void;
  duffle_last_len: () => number;
  summarize_inventory: (ptr: number, len: number) => number;
}

let instancePromise: Promise<DuffleWasmExports | null> | null = null;

function loadWasm(): Promise<DuffleWasmExports | null> {
  if (!instancePromise) {
    instancePromise = (async () => {
      try {
        const res = await fetch("/duffle_wasm.wasm");
        if (!res.ok) return null;
        const bytes = await res.arrayBuffer();
        const { instance } = await WebAssembly.instantiate(bytes, {});
        return instance.exports as unknown as DuffleWasmExports;
      } catch {
        return null;
      }
    })();
  }
  return instancePromise;
}

function withInput<T>(
  wasm: DuffleWasmExports,
  input: string,
  call: (ptr: number, len: number) => number
): T | null {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const inputBytes = encoder.encode(input);
  const inPtr = wasm.duffle_alloc(inputBytes.length);
  if (!inPtr) return null;
  new Uint8Array(wasm.memory.buffer, inPtr, inputBytes.length).set(inputBytes);

  const outPtr = call(inPtr, inputBytes.length);
  wasm.duffle_dealloc(inPtr, inputBytes.length);
  if (!outPtr) return null;

  const outLen = wasm.duffle_last_len();
  const outBytes = new Uint8Array(wasm.memory.buffer, outPtr, outLen);
  const result = decoder.decode(outBytes.slice());
  wasm.duffle_dealloc(outPtr, outLen);
  try {
    return JSON.parse(result) as T;
  } catch {
    return null;
  }
}

/** Summarize inventory rows in Rust/WASM. Returns null if unavailable. */
export async function summarizeInventoryWasm(
  rows: Array<Record<string, unknown>>
): Promise<InventorySummary | null> {
  const wasm = await loadWasm();
  if (!wasm) return null;
  return withInput<InventorySummary>(wasm, JSON.stringify(rows), (p, l) =>
    wasm.summarize_inventory(p, l)
  );
}

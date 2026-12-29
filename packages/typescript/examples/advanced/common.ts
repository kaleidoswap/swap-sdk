/** Support shared by the engine-level examples. None of it is part of the SDK. */
import { mkdir, stat, writeFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";

import {
  SwapClient,
  SwapMasterKey,
  isKaleidoSwapError,
  toJson,
  type Network,
} from "kaleidoswap";

type ExampleNetwork = "signet" | "regtest";

const STATE_DIR = new URL("../swaps/advanced/", import.meta.url);

const MAKERS = {
  signet: "https://maker.signet.kaleidoswap.com/v2",
  regtest: "http://localhost:9001/v2",
};
// Signet settles on Mutinynet, never testnet3: the two encode addresses
// identically, so a mismatch raises no error.
const BITCOIN_ESPLORAS = {
  signet: "https://esplora.mutinynet.kaleidoswap.com",
  regtest: "http://localhost:4002/api",
};
// Liquid has no signet: the L-BTC side of a signet swap is Liquid testnet.
const LIQUID_ESPLORAS = {
  signet: "https://blockstream.info/liquidtestnet/api",
  regtest: "http://localhost:4003/api",
};
const BITCOIN_PREFIXES = {
  signet: ["tb1", "m", "n", "2"],
  regtest: ["bcrt1", "m", "n", "2"],
};
const LIQUID_PREFIXES = {
  signet: ["tlq1", "tex1", "vjT", "vjU"],
  regtest: ["el1", "ert1"],
};

export function requiredEnv(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} must be set`);
  return value;
}

export function optionalInt(name: string, fallback: number): bigint {
  const raw = process.env[name];
  if (!raw) return BigInt(fallback);
  if (!/^\d+$/.test(raw))
    throw new Error(`${name}=${raw} is not an unsigned integer`);
  return BigInt(raw);
}

/**
 * `KALEIDO_NETWORK`: `signet`, the live KaleidoSwap maker, or `regtest`, this
 * repository's harness.
 */
export function network(): ExampleNetwork {
  const value = process.env.KALEIDO_NETWORK ?? "signet";
  if (value !== "signet" && value !== "regtest") {
    throw new Error(
      `KALEIDO_NETWORK=${value}: these examples run against "signet" (the live ` +
        `KaleidoSwap maker) or "regtest" (this repository's harness)`,
    );
  }
  return value;
}

export function makerUrl(net: ExampleNetwork): string {
  return process.env.KALEIDO_MAKER_URL ?? MAKERS[net];
}

export function apiClient(net: ExampleNetwork): SwapClient {
  return new SwapClient(makerUrl(net), 30n);
}

/** Our own view of both chains, independent of the maker. */
export const bitcoinEsplora = (net: ExampleNetwork): string =>
  process.env.BITCOIN_ESPLORA_URL ?? BITCOIN_ESPLORAS[net];
export const liquidEsplora = (net: ExampleNetwork): string =>
  process.env.LIQUID_ESPLORA_URL ?? LIQUID_ESPLORAS[net];

/**
 * The swap index and the master key. One BIP85 child per swap: reusing an
 * index reuses claim and refund material.
 */
export function swapKeys(net: Network): {
  swapIndex: bigint;
  master: SwapMasterKey;
} {
  return {
    swapIndex: optionalInt("KALEIDO_SWAP_INDEX", 0),
    master: SwapMasterKey.fromSwapMnemonic(
      requiredEnv("KALEIDO_SWAP_MNEMONIC"),
      net,
    ),
  };
}

/**
 * The binding exposes no address parser, and the spend that would reject a bad
 * one comes after the payment. A prefix check is not validation, but it
 * catches an address of another network.
 */
function address(name: string, kind: string, prefixes: string[]): string {
  const value = requiredEnv(name);
  if (!prefixes.some((prefix) => value.startsWith(prefix))) {
    throw new Error(
      `${name}=${value} does not look like a ${kind} address ` +
        `(expected one of ${prefixes.join(", ")})`,
    );
  }
  return value;
}

export const bitcoinAddress = (name: string, net: ExampleNetwork): string =>
  address(name, `${net} Bitcoin`, BITCOIN_PREFIXES[net]);
export const liquidAddress = (name: string, net: ExampleNetwork): string =>
  address(name, `${net} Liquid`, LIQUID_PREFIXES[net]);

export function checkLimits(
  amount: bigint,
  limits: { minimal: bigint; maximal: bigint },
): void {
  if (amount < limits.minimal || amount > limits.maximal) {
    throw new Error(
      `${amount} is outside the pair limits ${limits.minimal}-${limits.maximal}`,
    );
  }
}

/**
 * Writes a create response to `examples/swaps/advanced/<id>.json`, readable by
 * the owner only, and returns the path. It carries the swap's `swapAuth`, which
 * is issued once and which a cooperative refund or claim needs. Call it before
 * any money moves, and never log the response.
 */
export async function saveSwap(
  net: ExampleNetwork,
  swapIndex: bigint,
  response: { id: string },
): Promise<string> {
  await mkdir(STATE_DIR, { recursive: true });
  const path = fileURLToPath(new URL(`${response.id}.json`, STATE_DIR));
  // `toJson`, not `JSON.stringify`, which throws on the response's bigints.
  await writeFile(
    path,
    toJson({ swapIndex, makerUrl: makerUrl(net), response }, 2),
    { mode: 0o600 },
  );
  return path;
}

/** Terminal non-success states; without them a failure polls until the timeout. */
const FAILURE_STATES = new Set([
  "swap.expired",
  "transaction.lockupFailed",
  "invoice.failedToPay",
  "invoice.expired",
  "transaction.failed",
  "transaction.refunded",
]);

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const deadline = () =>
  Date.now() + Number(optionalInt("KALEIDO_WAIT_TIMEOUT_SECS", 3600)) * 1000;

/**
 * Polls until the swap reaches one of `targets` and returns it, printing each
 * status change. A failure status that is not a target throws. Production
 * wants `SwapWsApi`.
 */
export async function waitForAny(
  api: SwapClient,
  swapId: string,
  targets: string[],
): Promise<string> {
  const end = deadline();
  let previous = "";
  for (;;) {
    const { status } = await api.swap(swapId);
    if (status !== previous) {
      console.log(`status: ${status}`);
      previous = status;
    }
    if (targets.includes(status)) return status;
    if (FAILURE_STATES.has(status))
      throw new Error(
        `swap ${swapId} entered terminal failure status ${status}`,
      );
    if (Date.now() >= end)
      throw new Error(
        `timed out waiting for ${targets.join(", ")}; last was ${previous}`,
      );
    await sleep(2000);
  }
}

export async function waitForStatus(
  api: SwapClient,
  swapId: string,
  target: string,
): Promise<void> {
  await waitForAny(api, swapId, [target]);
}

export async function fileExists(path: string): Promise<boolean> {
  return stat(path).then(
    (entry) => entry.isFile(),
    () => false,
  );
}

export async function waitForFile(path: string): Promise<void> {
  const end = deadline();
  while (!(await fileExists(path))) {
    if (Date.now() >= end)
      throw new Error(`timed out waiting for wallet response ${path}`);
    await sleep(2000);
  }
}

export function die(error: unknown): never {
  if (isKaleidoSwapError(error)) {
    console.error(`\n${error.code}: ${error.message}`);
  } else {
    console.error(
      `\n${error instanceof Error ? error.message : String(error)}`,
    );
  }
  process.exit(1);
}

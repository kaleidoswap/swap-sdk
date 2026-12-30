/** Support shared by the engine-level examples. None of it is part of the SDK. */
import {
  ChainClient,
  ClientConfig,
  ClientConnection,
  EsploraBuilder,
  Network,
  SwapClient,
  SwapMasterKey,
  type ChainClientInterface,
  type SwapClientInterface,
  type SwapMasterKeyInterface,
} from "kaleidoswap-react-native";

/** What every engine-level swap needs. Build it once with `openEngine`. */
export interface Engine {
  network: Network;
  api: SwapClientInterface;
  /** Our own view of both chains, independent of the maker. */
  chain: ChainClientInterface;
  master: SwapMasterKeyInterface;
}

/**
 * Persists a create response before any money moves. It carries the swap's
 * `swapAuth`, which is issued once and which a cooperative refund or claim
 * needs. Keep it in app-private storage that is not backed up; never log it.
 */
export type SaveSwap = (
  swapIndex: bigint,
  response: { id: string },
) => Promise<void>;

/**
 * Signet settles on Mutinynet, never testnet3: the two encode addresses
 * identically, so a mismatch raises no error. Liquid has no signet: the L-BTC
 * side of a signet swap is Liquid testnet.
 */
export function openEngine(swapMnemonic: string): Engine {
  const network = Network.Signet;
  const esplora = (url: string) =>
    new ClientConnection.Esplora(EsploraBuilder.create({ url, timeout: 30n }));
  return {
    network,
    api: new SwapClient("https://maker.signet.kaleidoswap.com/v2", 30n),
    chain: new ChainClient(
      ClientConfig.create({
        network,
        bitcoin: esplora("https://esplora.mutinynet.kaleidoswap.com"),
        liquid: esplora("https://blockstream.info/liquidtestnet/api"),
      }),
    ),
    master: SwapMasterKey.fromSwapMnemonic(swapMnemonic, undefined, network),
  };
}

export function checkLimits(
  amount: bigint,
  limits: { minimal: bigint; maximal: bigint },
): void {
  if (amount < limits.minimal || amount > limits.maximal)
    throw new Error(
      `${amount} is outside the pair limits ${limits.minimal}-${limits.maximal}`,
    );
}

/** Terminal non-success states; without them a failure polls forever. */
const FAILURE_STATES = [
  "swap.expired",
  "transaction.lockupFailed",
  "invoice.failedToPay",
  "invoice.expired",
  "transaction.failed",
  "transaction.refunded",
];

/**
 * Polls until the swap reaches one of `targets` and returns it, reporting each
 * status change. A failure status that is not a target throws. Production
 * wants `SwapClient.ws()`.
 */
export async function waitForAny(
  api: SwapClientInterface,
  swapId: string,
  targets: string[],
  onStatus: (status: string) => void,
): Promise<string> {
  let previous = "";
  for (;;) {
    const { status } = await api.getSwap(swapId);
    if (status !== previous) onStatus(status);
    previous = status;
    if (targets.includes(status)) return status;
    if (FAILURE_STATES.includes(status))
      throw new Error(
        `swap ${swapId} entered terminal failure status ${status}`,
      );
    await new Promise((resolve) => setTimeout(resolve, 2000));
  }
}

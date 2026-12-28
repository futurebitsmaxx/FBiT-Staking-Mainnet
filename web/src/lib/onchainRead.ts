/**
 * Lightweight, read-only on-chain data for public pages (landing, trust, footer
 * ticker) and the app's stats.
 *
 * Deliberately imports NOTHING from the wallet stack (Reown / AppKit / Anchor):
 * pulling in lib/contracts/solana.ts just to read one account used to load and
 * start the whole WalletConnect kit on the landing page. Uses raw JSON-RPC over
 * fetch, with
 *   • in-flight de-duplication — components mounting together share ONE request;
 *   • a short TTL cache — moving between pages doesn't re-hit the RPC.
 * Callers that need data straight after a transaction pass `{ fresh: true }`.
 */
import { PublicKey } from '@solana/web3.js';
import { NETWORK_CONFIG } from '@/lib/config';
import { TEAM_TARGET_TIERS } from '@/types';
import type { PlatformStats } from '@/types';

/** FBiT's fixed initial supply (mint authority renounced — can never grow). */
export const FBIT_INITIAL_SUPPLY = 250_000_000;
const SCALE = 1e9; // 9 decimals

const STATS_TTL_MS  = 15_000;
const SUPPLY_TTL_MS = 60_000;

type CacheEntry<T> = { at: number; value: T };
const cache = new Map<string, CacheEntry<unknown>>();
const inFlight = new Map<string, Promise<unknown>>();

/** Runs `fn` once per key: concurrent callers share the promise; results are
 *  reused for `ttl` ms unless `fresh` is set. Failures are never cached. */
async function shared<T>(key: string, ttl: number, fresh: boolean, fn: () => Promise<T>): Promise<T> {
  if (!fresh) {
    const hit = cache.get(key) as CacheEntry<T> | undefined;
    if (hit && Date.now() - hit.at < ttl) return hit.value;
  }
  const running = inFlight.get(key) as Promise<T> | undefined;
  if (running) return running;
  const p = fn()
    .then((value) => { cache.set(key, { at: Date.now(), value }); return value; })
    .finally(() => inFlight.delete(key));
  inFlight.set(key, p);
  return p;
}

/** The app installs its rate-limited fetch (Helius free-tier cap) here; public pages use plain fetch. */
let rpcFetch: typeof fetch = (...a) => fetch(...a);
export function setRpcFetch(f: typeof fetch): void { rpcFetch = f; }

/** One JSON-RPC call to the configured Solana RPC. Throws on HTTP / RPC errors. */
export async function rpcCall<T = any>(method: string, params: unknown[]): Promise<T> {
  const res = await rpcFetch(NETWORK_CONFIG.solana.rpcUrl, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: method, method, params }),
  });
  if (!res.ok) throw new Error(`${method}: HTTP ${res.status}`);
  const json = await res.json();
  if (json.error) throw new Error(`${method}: ${json.error.message ?? 'RPC error'}`);
  return json.result as T;
}

function b64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** Live FBiT mint supply (ui units). Cached 60s, shared by every caller. */
export function getMintSupply(opts: { fresh?: boolean } = {}): Promise<number> {
  const mint = NETWORK_CONFIG.solana.stakeTokenAddress;
  return shared('supply:' + mint, SUPPLY_TTL_MS, !!opts.fresh, async () => {
    const r = await rpcCall<{ value: { uiAmountString: string } }>('getTokenSupply', [mint, { commitment: 'confirmed' }]);
    const s = Number(r?.value?.uiAmountString);
    if (!Number.isFinite(s) || s <= 0 || s > FBIT_INITIAL_SUPPLY) throw new Error('bad supply');
    return s;
  });
}

function platformPda(): PublicKey {
  const programId = new PublicKey(NETWORK_CONFIG.solana.contractAddress);
  return PublicKey.findProgramAddressSync([new TextEncoder().encode('platform')], programId)[0];
}

/**
 * Reads the Platform account's raw bytes. Layout (offsets incl. the 8-byte
 * discriminator) matches `Platform` in contracts/solana/programs/fbit-staking/src/lib.rs:
 *   72 stake_token_mint · 104 reward_rate · 112 referral_reward_rate · 120 total_staked
 *   128 total_users · 136 reward_pool_balance · 144 is_paused · 145 base_apy[1]
 *   153 team_tier_min_staked[10] · 233 team_tier_bonus_bps[10] · 313 total_burned
 *   337 is_renounced · 338 fee_recipient · 370 total_fees_collected · 379 total_reserve
 *   387 total_emission_released · 395 emission_start_time · 403 annual_emission
 *   411 burn_bps · 419 referral_percentages[10] · 499 last_release_time
 *   507 v5_activated_at · 515 team_window_start · 523 budget · 531 paid · 539 total
 */
async function readPlatformStats(): Promise<PlatformStats | null> {
  const info = await rpcCall<{ value: { data: [string, string] } | null }>(
    'getAccountInfo', [platformPda().toBase58(), { encoding: 'base64', commitment: 'confirmed' }],
  );
  if (!info?.value) return null;
  const d = b64ToBytes(info.value.data[0]);
  const dv = new DataView(d.buffer, d.byteOffset, d.byteLength);

  const u64 = (off: number) => dv.getBigUint64(off, true);
  const i64 = (off: number) => dv.getBigInt64(off, true);
  const u64ToNum = (off: number) => Number(u64(off));
  const toFBiT = (off: number) => Number(u64(off)) / SCALE;

  const totalStakedRaw        = u64(120);
  const annualEmissionRaw     = u64(403);
  const totalReserve          = toFBiT(379);
  const totalEmissionReleased = toFBiT(387);
  const emissionStartTime     = Number(i64(395));
  const lastReleaseTimeRaw    = i64(499);
  const lastReleaseTime       = lastReleaseTimeRaw !== 0n ? Number(lastReleaseTimeRaw) : emissionStartTime;
  const annualEmission        = toFBiT(403);
  const totalStaked           = toFBiT(120);

  // Live dynamic APY: annualEmission / totalStaked × 10000 (bps), same formula as on-chain.
  const baseApy0 = u64ToNum(145);
  let effectiveAPY = Math.min(30_000, Math.max(1_000, baseApy0 || 1_000));
  if (annualEmissionRaw > 0n && totalStakedRaw > 0n) {
    effectiveAPY = Math.min(30_000, Math.max(1_000, Number((annualEmissionRaw * 10_000n) / totalStakedRaw)));
  }

  // Releasable emission since the LAST release (see release_emission in lib.rs).
  let releasableEmission = 0;
  if (annualEmission > 0 && emissionStartTime > 0 && totalReserve > 0) {
    const elapsed = Math.max(0, Math.floor(Date.now() / 1000) - lastReleaseTime);
    releasableEmission = Math.max(0, Math.min(totalReserve, annualEmission * (elapsed / (365 * 24 * 3600))));
  }

  // v5.2: the contract enforces its fixed tier table, so that table IS the rule
  // (the on-chain copy at 153/233 can lag until the next stake/claim/sync).
  const teamTiers: PlatformStats['teamTiers'] = TEAM_TARGET_TIERS.map((t) => ({
    tier: t.tier, label: t.label, color: t.color,
    minTeamStaked: t.minTeamStaked,
    bonusBps: t.bonusBps,
    bonusPercentage: t.bonusBps / 100,
  }));

  const referralPercentages = Array.from({ length: 10 }, (_, i) => u64ToNum(419 + i * 8));

  // Burn: total_burned (@313) only counts the staking program's own claim /
  // compound burns. The true on-chain burn is 250M − live supply (also covers
  // direct wallet burns). Falls back to the counter if supply can't be read.
  const stakingBurned = toFBiT(313);
  let totalBurned = stakingBurned;
  let currentSupply: number | undefined;
  try {
    currentSupply = await getMintSupply();
    totalBurned = Math.max(stakingBurned, FBIT_INITIAL_SUPPLY - currentSupply);
  } catch (e) {
    console.warn('[platformStats] mint supply unavailable, showing staking burns only:', e);
  }

  const hasV5 = d.length >= 547;

  return {
    totalStaked,
    totalUsers:            u64ToNum(128),
    rewardPoolBalance:     toFBiT(136),
    rewardRate:            u64ToNum(104),
    referralRewardRate:    u64ToNum(112),
    isPaused:              d[144] === 1,
    totalBurned,
    stakingBurned,
    otherBurned:           Math.max(0, totalBurned - stakingBurned),
    currentSupply,
    annualEmission,
    burnBps:               u64ToNum(411),
    effectiveAPY,
    isRenounced:           d[337] === 1,
    feeRecipient:          new PublicKey(d.subarray(338, 370)).toBase58(),
    totalFeesCollected:    toFBiT(370),
    totalReserve,
    emissionStartTime,
    totalEmissionReleased,
    releasableEmission,
    teamTiers,
    referralPercentages: referralPercentages.some(v => v > 0) ? referralPercentages : undefined,
    v5ActivatedAt:        hasV5 ? Number(i64(507)) : 0,
    teamWindowStart:      hasV5 ? Number(i64(515)) : 0,
    teamWindowBudget:     hasV5 ? toFBiT(523) : 0,
    teamWindowPaid:       hasV5 ? toFBiT(531) : 0,
    teamRewardsPaidTotal: hasV5 ? toFBiT(539) : 0,
  };
}

/** Platform stats, shared + cached 15s. Pass `{ fresh: true }` right after a tx. */
export async function fetchPlatformStats(opts: { fresh?: boolean } = {}): Promise<PlatformStats | null> {
  try {
    return await shared('platform', STATS_TTL_MS, !!opts.fresh, readPlatformStats);
  } catch (err) {
    console.warn('[platformStats] failed:', err);
    return null;
  }
}

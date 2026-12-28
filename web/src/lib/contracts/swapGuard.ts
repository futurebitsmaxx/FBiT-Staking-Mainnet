/**
 * Swap transaction guard.
 *
 * The swap transaction is built by Jupiter's server, not by us. If that API (or
 * the network path to it) were ever compromised, it could hand back a transaction
 * that drains the wallet, and the user would sign it thinking it is a swap. So
 * before the wallet ever sees it we check:
 *  - the user is the only signer and pays the fee;
 *  - every top-level instruction targets a known program;
 *  - raw Token/System/ATA instructions (the only ones that can move funds outside
 *    Jupiter's own program) are limited to the wrap/unwrap-SOL shapes Jupiter emits;
 *  - the single Jupiter `route` pays out to the user's OWN token account for the
 *    quoted output mint, with no redirect destination and only our fee account;
 *  - it spends from the user's own account for the input mint, with the exact
 *    quoted input amount, no worse output, no wider slippage and no higher fee;
 *  - the priority fee is capped, so the SOL balance can't be burned as fees.
 * Any surprise → refuse. A refused swap costs the user nothing.
 *
 * Kept free of wallet/UI imports so it can be unit-tested in plain Node.
 */
import { ComputeBudgetProgram, PublicKey, SystemProgram, VersionedTransaction } from '@solana/web3.js';
import { TOKEN_PROGRAM_ID, ASSOCIATED_TOKEN_PROGRAM_ID } from '@solana/spl-token';

export const JUPITER_V6_PROGRAM = 'JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4';
// `route` — the only variant lite-api emits today. If Jupiter switches variants,
// swaps are refused (safe) until this guard is taught the new layout.
const JUP_ROUTE_DISC = 'e517cb977ae3ad2a';
const MAX_PRIORITY_FEE_LAMPORTS = BigInt(10_000_000); // 0.01 SOL cap on CU price × limit
const TOKEN_2022_PROGRAM = new PublicKey('TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb');
const WSOL_MINT = new PublicKey('So11111111111111111111111111111111111111112');

const ALLOWED_PROGRAMS = new Set<string>([
  JUPITER_V6_PROGRAM,
  ComputeBudgetProgram.programId.toBase58(),
  SystemProgram.programId.toBase58(),
  TOKEN_PROGRAM_ID.toBase58(),
  ASSOCIATED_TOKEN_PROGRAM_ID.toBase58(),
]);

function ataOf(owner: PublicKey, mint: PublicKey, tokenProgram: PublicKey): PublicKey {
  return PublicKey.findProgramAddressSync(
    [owner.toBuffer(), tokenProgram.toBuffer(), mint.toBuffer()], ASSOCIATED_TOKEN_PROGRAM_ID,
  )[0];
}

const hex = (b: Uint8Array) => Array.from(b, x => x.toString(16).padStart(2, '0')).join('');

export class SwapGuardError extends Error {
  constructor(public readonly reason: string) {
    super('Swap transaction failed a safety check and was not signed. Please try again later.');
  }
}

/** What the user was shown and agreed to; the transaction must match it. */
export interface ExpectedSwap {
  inputMint:      string;
  inAmountRaw:    string;
  outAmountRaw:   string;
  slippageBps:    number;
  maxFeeBps:      number;
}

export function assertSafeJupiterTx(
  tx: VersionedTransaction,
  owner: PublicKey,
  outputMint: string,
  feeAccounts: string[],
  expected: ExpectedSwap,
): void {
  const msg  = tx.message;
  const keys = msg.staticAccountKeys;
  const reject = (why: string): never => {
    console.error('[swap-guard] rejected swap transaction:', why);
    throw new SwapGuardError(why);
  };
  // Static key or nothing: signers and program ids are always static; an index that
  // points into a lookup table is treated as unknown.
  const keyAt = (i: number | undefined): PublicKey | null =>
    (i !== undefined && i < keys.length ? keys[i] : null);

  if (!keys[0]?.equals(owner)) reject('fee payer is not the connected wallet');
  if (msg.header.numRequiredSignatures !== 1) reject('extra signers required');

  const wsolAta = ataOf(owner, WSOL_MINT, TOKEN_PROGRAM_ID);
  const outMint = new PublicKey(outputMint);
  const ownOutAccounts = [ataOf(owner, outMint, TOKEN_PROGRAM_ID), ataOf(owner, outMint, TOKEN_2022_PROGRAM)];
  const inMint = new PublicKey(expected.inputMint);
  const ownInAccounts = [ataOf(owner, inMint, TOKEN_PROGRAM_ID), ataOf(owner, inMint, TOKEN_2022_PROGRAM)];
  const allowedFee = new Set(feeAccounts);

  let jupiterIxCount = 0;
  let cuLimit = 1_400_000;              // worst case when no explicit limit is set
  let cuPrice = BigInt(0);              // micro-lamports per CU

  for (const ix of msg.compiledInstructions) {
    const program = keyAt(ix.programIdIndex);
    if (!program || !ALLOWED_PROGRAMS.has(program.toBase58())) {
      reject(`unexpected program ${program?.toBase58() ?? '(lookup table)'}`);
    }
    const pid = program!.toBase58();
    const d   = ix.data;
    const acc = (i: number) => keyAt(ix.accountKeyIndexes[i]);

    if (pid === ComputeBudgetProgram.programId.toBase58()) {
      const dv = new DataView(d.buffer, d.byteOffset, d.byteLength);
      if (d[0] === 2 && d.length >= 5) { cuLimit = dv.getUint32(1, true); continue; }
      if (d[0] === 3 && d.length >= 9) { cuPrice = dv.getBigUint64(1, true); continue; }
      reject(`compute-budget instruction ${d[0]} not allowed`);
    }

    if (pid === ASSOCIATED_TOKEN_PROGRAM_ID.toBase58()) {
      // Create (idempotent) ATA: payer [0] and wallet [2] must both be the user.
      if (acc(0)?.equals(owner) && acc(2)?.equals(owner)) continue;
      reject('token account created for someone else');
    }

    if (pid === JUPITER_V6_PROGRAM) {
      jupiterIxCount++;
      const disc = hex(d.subarray(0, 8));
      if (disc !== JUP_ROUTE_DISC) reject(`unknown Jupiter instruction ${disc}`);
      // route accounts: [0] token program, [1] user authority, [2] user source,
      // [3] user destination, [4] optional redirect destination (None = program id),
      // [5] destination mint, [6] platform fee account (None = program id).
      if (!acc(1)?.equals(owner)) reject('swap authority is not the user');
      const src = acc(2);
      if (!src || !ownInAccounts.some(a => a.equals(src))) reject('swap spends from an unexpected account');
      // Instruction args end with: in_amount u64, quoted_out_amount u64,
      // slippage_bps u16, platform_fee_bps u8 (19 bytes, after the route plan).
      // Checked against the quote the user saw, so a tampered transaction can't
      // spend more, accept a worse price, widen slippage or raise the fee.
      if (d.length < 8 + 4 + 19) reject('swap instruction too short');
      const tail = new DataView(d.buffer, d.byteOffset + d.length - 19, 19);
      const inAmt   = tail.getBigUint64(0, true);
      const outAmt  = tail.getBigUint64(8, true);
      const slip    = tail.getUint16(16, true);
      const feeBps  = tail.getUint8(18);
      if (inAmt !== BigInt(expected.inAmountRaw)) reject(`swap input ${inAmt} differs from the quote`);
      if (outAmt < BigInt(expected.outAmountRaw)) reject(`swap output ${outAmt} below the quote`);
      if (slip > expected.slippageBps) reject(`slippage ${slip} above the chosen ${expected.slippageBps}`);
      if (feeBps > expected.maxFeeBps) reject(`platform fee ${feeBps} bps above ${expected.maxFeeBps}`);
      const dest = acc(3);
      if (!dest || !ownOutAccounts.some(a => a.equals(dest))) reject('swap output goes to a foreign account');
      const redirect = acc(4);
      if (!redirect || !(redirect.toBase58() === JUPITER_V6_PROGRAM || redirect.equals(dest!))) {
        reject('swap output redirected');
      }
      const fee = acc(6);
      if (!fee || !(fee.toBase58() === JUPITER_V6_PROGRAM || allowedFee.has(fee.toBase58()))) {
        reject('unknown platform fee account');
      }
      continue;
    }

    if (pid === TOKEN_PROGRAM_ID.toBase58()) {
      // 17 = SyncNative (wrap), 9 = CloseAccount (unwrap) — close must refund the user.
      if (d[0] === 17) continue;
      if (d[0] === 9) {
        if (acc(1)?.equals(owner)) continue;
        reject('token close sends rent elsewhere');
      }
      reject(`token instruction ${d[0]} not allowed`);
    }

    if (pid === SystemProgram.programId.toBase58()) {
      // Only allowed: SOL → the user's own wSOL account (transfer, discriminator 2).
      const disc = d.length >= 4 ? (d[0] | (d[1] << 8) | (d[2] << 16) | (d[3] << 24)) : -1;
      if (disc === 2 && acc(1)?.equals(wsolAta)) continue;
      reject('system instruction not allowed');
    }
  }

  if (jupiterIxCount !== 1) reject(`expected exactly one Jupiter swap, got ${jupiterIxCount}`);
  const priorityFee = (cuPrice * BigInt(cuLimit)) / BigInt(1_000_000);
  if (priorityFee > MAX_PRIORITY_FEE_LAMPORTS) reject(`priority fee too high (${priorityFee} lamports)`);
}

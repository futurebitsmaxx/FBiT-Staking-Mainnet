/**
 * Detects wallet secrets (seed phrases, private keys) in free text.
 *
 * Used by the support chat on BOTH sides:
 *  - client: the message is never sent, so the secret never leaves the browser;
 *  - server: defence in depth, never forwarded to the AI provider or logged.
 *
 * Scammers routinely tell victims to "paste your recovery phrase to verify your
 * wallet". A user who falls for that inside our own chat must not have the
 * phrase transmitted anywhere.
 */
import { wordlist } from '@scure/bip39/wordlists/english.js';
import { Keypair } from '@solana/web3.js';

const BIP39 = new Set(wordlist);

/** 12+ consecutive BIP39 words. Normal sentences break the run quickly
 *  ("the", "my", "how", "is" are not BIP39 words). */
function hasSeedPhrase(text: string): boolean {
  const words = text.toLowerCase().split(/[^a-z]+/).filter(Boolean);
  let run = 0;
  for (const w of words) {
    run = BIP39.has(w) ? run + 1 : 0;
    if (run >= 12) return true;
  }
  return false;
}

const B58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
function b58decode(s: string): Uint8Array | null {
  let n = BigInt(0);
  for (const c of s) {
    const v = B58.indexOf(c);
    if (v < 0) return null;
    n = n * BigInt(58) + BigInt(v);
  }
  const out: number[] = [];
  while (n > BigInt(0)) { out.unshift(Number(n & BigInt(255))); n >>= BigInt(8); }
  for (const c of s) { if (c === '1') out.unshift(0); else break; }
  return Uint8Array.from(out);
}

/** A Solana secret key is seed(32) || pubkey(32). Checking that the second half
 *  is really derived from the first half means a 64-byte TRANSACTION SIGNATURE
 *  (same length, often pasted into support chats) is never mistaken for a key. */
function isSolanaSecretKey(bytes: Uint8Array | null): boolean {
  if (!bytes || bytes.length !== 64) return false;
  try {
    const kp = Keypair.fromSeed(bytes.slice(0, 32));
    return kp.publicKey.toBytes().every((b, i) => b === bytes[32 + i]);
  } catch {
    return false;
  }
}

function hasPrivateKey(text: string): boolean {
  for (const m of text.match(/[1-9A-HJ-NP-Za-km-z]{80,90}/g) ?? []) {
    if (isSolanaSecretKey(b58decode(m))) return true;
  }
  for (const m of text.match(/\[\s*\d{1,3}(?:\s*,\s*\d{1,3}){63}\s*\]/g) ?? []) {
    const nums = m.slice(1, -1).split(',').map(x => Number(x.trim()));
    if (nums.every(x => x <= 255) && isSolanaSecretKey(Uint8Array.from(nums))) return true;
  }
  return false;
}

export function containsWalletSecret(text: string): boolean {
  return hasSeedPhrase(text) || hasPrivateKey(text);
}

export const SECRET_WARNING =
  '⚠️ STOP: this looks like a seed phrase or private key, so it was NOT sent. ' +
  'Never share it with anyone, including FBiT support (we will never ask for it). ' +
  'Anyone who has it can take everything in your wallet. If you already shared it ' +
  'somewhere, create a new wallet right away and move your funds there.';

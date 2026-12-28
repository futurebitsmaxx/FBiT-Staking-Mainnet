'use client';

import React, { useEffect, useState } from 'react';
import Reveal from './Reveal';
import type { PlatformStats } from '@/types';

// Where all 250,000,000 FBiT are RIGHT NOW, read live from the chain:
//   reserve / reward pool / staked  → Platform account counters
//   burned                          → 250M − live mint supply
//   circulating                     → everything else (wallets + DEX pools)
// Categorical palette validated with the dataviz skill's validate_palette.js
// (dark mode, surface #0f1729: lightness band, chroma floor, adjacent-pair CVD
// separation, normal-vision floor, contrast — all PASS). Order is fixed; the
// colour follows the category, never its size.
const INITIAL = 250_000_000;
const ROWS = [
  { key: 'reserve',     label: 'Emission Reserve',     color: '#00A844', note: 'Locked in the program, released to the reward pool at 12M / year' },
  { key: 'staked',      label: 'Staked by Users',      color: '#338ced', note: 'Currently locked in active stakes' },
  { key: 'pool',        label: 'Reward Pool',          color: '#d28e05', note: 'Ready to pay staking & referral rewards' },
  { key: 'circulating', label: 'Circulating',          color: '#0891B2', note: 'In holder wallets and DEX liquidity pools' },
  { key: 'burned',      label: 'Burned Forever',       color: '#eb6263', note: 'Permanently removed from supply' },
] as const;

function fmt(n: number): string {
  return Math.round(n).toLocaleString('en-US');
}

export default function LandingTokenomics() {
  const [stats, setStats] = useState<PlatformStats | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let cancelled = false;
    // Shared + cached with the other live sections on the page (one RPC call).
    import('@/lib/onchainRead')
      .then((m) => m.fetchPlatformStats())
      .then((s) => { if (!cancelled) { setStats(s); setFailed(!s); } })
      .catch(() => { if (!cancelled) setFailed(true); });
    return () => { cancelled = true; };
  }, []);

  const values: Record<string, number> | null = stats ? (() => {
    const burned = stats.totalBurned;
    const reserve = stats.totalReserve;
    const staked = stats.totalStaked;
    const pool = stats.rewardPoolBalance;
    const circulating = Math.max(0, INITIAL - burned - reserve - staked - pool);
    return { reserve, staked, pool, circulating, burned };
  })() : null;

  const loading = !stats && !failed;

  return (
    <section id="tokenomics" className="max-w-4xl mx-auto px-4 sm:px-6 py-12 sm:py-16">
      <Reveal>
        <div className="text-center mb-8">
          <h2 className="gradient-text font-display font-extrabold text-3xl sm:text-4xl mb-2">Tokenomics</h2>
          <p className="text-text-muted text-sm sm:text-base">
            250,000,000 FBiT max supply — mint authority renounced, supply can only go down
          </p>
        </div>
      </Reveal>

      <Reveal delay={80}>
        <div className="glass-card">
          <div className="flex items-center justify-between gap-3 mb-5 flex-wrap">
            <p className="text-text-muted text-[11px] font-display uppercase tracking-wider flex items-center gap-1.5">
              <span className="w-1.5 h-1.5 rounded-full bg-brand-400 animate-pulse" /> Where every FBiT is now — live on-chain
            </p>
            {stats?.currentSupply != null && (
              <p className="text-text-muted text-xs font-mono">
                Current supply <span className="text-text-primary font-semibold">{fmt(stats.currentSupply)}</span>
              </p>
            )}
          </div>

          {failed ? (
            <p className="text-text-muted text-sm text-center py-6">Live data is unavailable right now — please refresh in a moment.</p>
          ) : (
            <div className="space-y-4">
              {ROWS.map((r) => {
                const v = values?.[r.key] ?? 0;
                const pct = values ? (v / INITIAL) * 100 : 0;
                const pctLabel = pct >= 10 ? pct.toFixed(1) : pct.toFixed(2);
                return (
                  <div key={r.key} title={values ? `${r.label}: ${fmt(v)} FBiT (${pctLabel}% of 250M) — ${r.note}` : undefined}>
                    <div className="flex items-baseline justify-between gap-3 mb-1.5 text-sm">
                      <span className="flex items-center gap-2 min-w-0">
                        <span className="w-2.5 h-2.5 rounded-full shrink-0" style={{ background: r.color }} />
                        <span className="font-display font-medium">{r.label}</span>
                      </span>
                      <span className={`font-mono text-text-muted text-xs shrink-0 ${loading ? 'animate-pulse' : ''}`}>
                        {values ? <>{fmt(v)} FBiT · <span className="text-text-primary font-semibold">{pctLabel}%</span></> : '···'}
                      </span>
                    </div>
                    <div className="h-2.5 rounded-full bg-surface-800 overflow-hidden">
                      <div
                        className="h-full rounded-full transition-all duration-700"
                        style={{ width: values ? `${Math.max(pct, 1)}%` : '0%', background: r.color }}
                      />
                    </div>
                    <p className="text-text-muted/70 text-[11px] mt-1 hidden sm:block">{r.note}</p>
                  </div>
                );
              })}
            </div>
          )}

          <p className="text-text-muted text-[11px] mt-6 pt-4 border-t border-white/10 leading-relaxed">
            Initial allocation: 229,830,026 FBiT staking reserve (91.9%) · 20,169,974 FBiT liquidity (8.1%).
            Figures above are read from the Platform account and the FBiT mint on every visit.
          </p>
        </div>
      </Reveal>
    </section>
  );
}

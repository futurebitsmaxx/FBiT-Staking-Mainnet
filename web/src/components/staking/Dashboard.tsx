'use client';

import React, { useState, useEffect, useCallback } from 'react';
import Link from 'next/link';
import toast from 'react-hot-toast';
import { useWallet } from '@/context/WalletContext';
import { useAppStore } from '@/lib/store';
import { useContract } from '@/hooks/useContract';
import {
  formatNumber,
  getTimeRemaining,
  calculatePendingReward,
  calculateLivePendingReward,
  getLockPeriodInfo,
  canClaimRewards,
  getNextClaimLabel,
  getDailyReward,
} from '@/lib/utils';
import { getExplorerTxUrl } from '@/lib/config';
import { checkRateLimit, sanitizeErrorMessage } from '@/lib/security';
import ContractSetupNotice from '@/components/ui/ContractSetupNotice';
import UsdValue from '@/components/ui/UsdValue';
import { useTokenPrice } from '@/hooks/useTokenPrice';
import { LOCK_PERIOD, TEAM_TARGET_TIERS, TEAM_REWARD_WINDOW_DAYS, TEAM_REWARD_WINDOW_PERCENT, teamTargetRewardAmount, teamTargetPaidTotal, type PlatformStats } from '@/types';
import { solanaGetTokenBalance } from '@/lib/contracts/solana';

type ActionKey = string;

export default function Dashboard() {
  const { address, solanaAddress } = useWallet();
  const {
    selectedNetwork,
    platformStats,
    getWalletData,
    claimStakeReward,
    compoundStakeReward,
    unstakeEntry,
    addTransaction,
    loadOnChainData,
    setConnectGateOpen,
  } = useAppStore();
  const contract = useContract();
  const { pairs: pricePairs } = useTokenPrice();
  const fbitPriceUsd = pricePairs[0]?.priceUsd ? Number(pricePairs[0].priceUsd) : null;

  // Re-render every second so pending rewards tick live
  const [, setTick] = useState(0);
  useEffect(() => {
    const id = setInterval(() => setTick(t => t + 1), 1000);
    return () => clearInterval(id);
  }, []);

  // Direct balance fetch — reads straight from RPC into local state
  const [tokenBalance, setTokenBalance] = useState(0);
  const [balanceFetching, setBalanceFetching] = useState(false);

  const fetchTokenBalance = useCallback(async () => {
    if (!address) return;
    setBalanceFetching(true);
    try {
      let bal = 0;
      const addr = solanaAddress ?? address;
      if (addr) bal = await solanaGetTokenBalance(addr);
      setTokenBalance(bal);
      loadOnChainData(address, { tokenBalance: bal });
    } catch (err) {
      console.warn('[fetchTokenBalance] failed:', err);
    } finally {
      setBalanceFetching(false);
    }
  }, [address, solanaAddress, selectedNetwork, loadOnChainData]);

  useEffect(() => {
    if (!address) { setTokenBalance(0); setBalanceFetching(false); return; }
    fetchTokenBalance();
    const id = setInterval(fetchTokenBalance, 30_000);
    return () => clearInterval(id);
  }, [address, fetchTokenBalance]);

  // Pull platform stats + user data on connect/network-switch, then poll every 30 s
  useEffect(() => {
    if (!address) return;
    void contract.syncPlatformStats().catch(() => {});
    void contract.syncUserData().catch(() => {});
    const id = setInterval(() => {
      void contract.syncPlatformStats().catch(() => {});
      void contract.syncUserData().catch(() => {});
    }, 60_000);
    return () => clearInterval(id);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [address, selectedNetwork]);

  const [loading, setLoading] = useState<Record<ActionKey, boolean>>({});
  const [showHistory, setShowHistory] = useState(false);

  const walletData = getWalletData();
  const stakes = walletData?.stakes ?? [];
  const userAccount = walletData?.userAccount ?? null;
  const referralInfo = walletData?.referralInfo ?? null;
  const transactions = walletData?.transactions ?? [];

  // team_size on-chain is only updated when remaining_accounts are passed at stake time.
  // Use the full-depth BFS network count as fallback so Dashboard matches ReferralPanel.
  // Must be fullNetworkSize (unbounded depth), not referrals.length (capped at the
  // 10 reward-eligible levels) — a downline chain can run deeper than that.
  const networkTotal = referralInfo?.fullNetworkSize ?? 0;
  const effectiveTeamSize = Math.max(userAccount?.teamSize ?? 0, networkTotal);
  // Team Target Reward eligibility deliberately uses ONLY the on-chain downline
  // stake (userAccount.downlineStaked — own stake excluded, 10 levels deep): it is
  // exactly what claim_team_target_reward checks, so the card can never show a
  // tier as reached that the contract would then refuse to pay.

  const activeStakes = stakes
    .filter(s => s.isActive)
    .filter(s => {
      const id = typeof s.id === 'number' ? s.id : parseInt(String(s.id), 10);
      return Number.isFinite(id) && id >= 0 && Number.isInteger(id);
    });
  const totalUserStaked = activeStakes.reduce((a, s) => a + s.amount, 0);
  // Always use live platform APY for reward display — APY is dynamic (not locked at stake time)
  const liveApyBps = platformStats.effectiveAPY || 1000;

  // Live display reward — counts smoothly every second for visual feedback.
  // Actual claimable amount (on-chain, discrete 6h intervals) is used inside handleClaim/handleCompound.
  const getLiveDisplay = (s: typeof activeStakes[0]) =>
    calculateLivePendingReward(s.amount, liveApyBps, s.lastClaimAt);

  // Fallback for claim handler when on-chain result.reward is 0.
  const getDiscretePending = (s: typeof activeStakes[0]) =>
    s.pendingReward !== undefined ? s.pendingReward : calculatePendingReward(s.amount, liveApyBps, s.lastClaimAt);

  const totalPending = activeStakes.reduce((a, s) => a + getLiveDisplay(s), 0);
  const totalClaimed = stakes.reduce((a, s) => a + s.totalClaimed, 0);

  const setActionLoading = (key: ActionKey, v: boolean) =>
    setLoading(prev => ({ ...prev, [key]: v }));

  const handleClaim = useCallback(async (stakeId: number | string) => {
    const stake = stakes.find(s => s.id === stakeId);
    if (!stake) return;
    // Guard: stakeId must be a non-negative integer — stale localStorage can hold "" or NaN
    const numericId = typeof stakeId === 'number' ? stakeId : parseInt(String(stakeId), 10);
    if (!Number.isFinite(numericId) || numericId < 0) {
      toast.error('Stake data is stale — refreshing from chain…');
      void contract.syncUserData().catch(() => {});
      return;
    }
    if (!checkRateLimit('claim', { maxCalls: 5, windowMs: 60_000 })) {
      toast.error('Too many claim attempts. Please wait a minute.');
      return;
    }
    const key = `${stakeId}-claim`;
    setActionLoading(key, true);
    try {
      if (!contract.isLive) throw new Error('Contract not configured. Set up your deployment addresses to execute on-chain transactions.');
      const result = await contract.claimRewards(stakeId, stake.stakedAt);
      const txHash = result.txHash;
      // result.reward is already the true net amount (post fee, burn, and the
      // claim-time referral cut) read directly from the confirmed transaction's
      // own on-chain event — not a client-side estimate (see solanaClaimRewards).
      const net    = result.reward > 0 ? result.reward : getDiscretePending(stake);
      const burned = result.burned; // exact, from the same transaction's TokensBurned event (may be null on a parse failure)

      void contract.syncPlatformStats().catch(() => {});
      void contract.syncUserData().catch(() => {});
      void fetchTokenBalance();

      claimStakeReward(stakeId, net);

      const burnedLabel = burned != null ? ` (burned ${formatNumber(burned)})` : '';
      addTransaction({
        id: Date.now().toString(),
        type: 'claim',
        label: `Claimed ${formatNumber(net)} FBiT${burnedLabel}`,
        amount: net,
        txHash,
        timestamp: Date.now(),
        status: 'success',
        network: selectedNetwork,
      });
      toast.success(
        burned != null
          ? `✓ Claimed ${formatNumber(net)} FBiT · ${formatNumber(burned)} FBiT burned 🔥`
          : `✓ Claimed ${formatNumber(net)} FBiT`
      );
    } catch (err: any) {
      console.error('[handleClaim] error:', err);
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('invalid BigNumberish') || msg.includes('BigNumberish')) {
        toast.error('Transaction failed — please refresh the page and try again.');
        void contract.syncUserData().catch(() => {});
      } else {
        toast.error(sanitizeErrorMessage(err));
      }
    } finally {
      setActionLoading(key, false);
    }
  }, [stakes, contract, platformStats, claimStakeReward, addTransaction, selectedNetwork, fetchTokenBalance]);

  const handleCompound = useCallback(async (stakeId: number | string) => {
    const stake = stakes.find(s => s.id === stakeId);
    if (!stake) return;
    const numericId = typeof stakeId === 'number' ? stakeId : parseInt(String(stakeId), 10);
    if (!Number.isFinite(numericId) || numericId < 0) {
      toast.error('Stake data is stale — refreshing from chain…');
      void contract.syncUserData().catch(() => {});
      return;
    }
    if (!checkRateLimit('compound', { maxCalls: 5, windowMs: 60_000 })) {
      toast.error('Too many compound attempts. Please wait a minute.');
      return;
    }
    const key = `${stakeId}-compound`;
    setActionLoading(key, true);
    try {
      if (!contract.isLive) throw new Error('Contract not configured. Set up your deployment addresses to execute on-chain transactions.');
      const result = await contract.compoundRewards(stakeId, stake.stakedAt);
      const txHash = result.txHash;
      // result.reward is already the true net compound amount (post fee, burn,
      // and the claim-time referral cut), read from the confirmed transaction's
      // own on-chain event — not a client-side estimate (see solanaCompoundRewards).
      const net    = result.reward > 0 ? result.reward : getDiscretePending(stake);
      const burned = result.burned; // exact, from the same transaction's TokensBurned event (may be null on a parse failure)

      void contract.syncPlatformStats().catch(() => {});
      void contract.syncUserData().catch(() => {});

      compoundStakeReward(stakeId, net);

      const burnedLabel = burned != null ? ` (burned ${formatNumber(burned, 8)})` : '';
      addTransaction({
        id: Date.now().toString(),
        type: 'compound',
        label: `Compounded ${formatNumber(net, 8)} FBiT${burnedLabel}`,
        amount: net,
        txHash,
        timestamp: Date.now(),
        status: 'success',
        network: selectedNetwork,
      });
      toast.success(
        burned != null
          ? `↑ Compounded ${formatNumber(net, 8)} FBiT · ${formatNumber(burned, 8)} FBiT burned 🔥`
          : `↑ Compounded ${formatNumber(net, 8)} FBiT`
      );
    } catch (err: any) {
      console.error('[handleCompound] error:', err);
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('invalid BigNumberish') || msg.includes('BigNumberish')) {
        toast.error('Transaction failed — please refresh the page and try again.');
        void contract.syncUserData().catch(() => {});
      } else {
        toast.error(sanitizeErrorMessage(err));
      }
    } finally {
      setActionLoading(key, false);
    }
  }, [stakes, contract, platformStats, compoundStakeReward, addTransaction, selectedNetwork]);

  const handleUnstake = useCallback(async (stakeId: number | string) => {
    const stake = stakes.find(s => s.id === stakeId);
    if (!stake) return;
    const numericId = typeof stakeId === 'number' ? stakeId : parseInt(String(stakeId), 10);
    if (!Number.isFinite(numericId) || numericId < 0) {
      toast.error('Stake data is stale — refreshing from chain…');
      void contract.syncUserData().catch(() => {});
      return;
    }
    if (!checkRateLimit('unstake', { maxCalls: 3, windowMs: 60_000 })) {
      toast.error('Too many unstake attempts. Please wait a minute.');
      return;
    }
    const key = `${stakeId}-unstake`;
    setActionLoading(key, true);
    try {
      if (!contract.isLive) throw new Error('Contract not configured. Set up your deployment addresses to execute on-chain transactions.');
      const result = await contract.unstake(stakeId, stake.stakedAt);
      const txHash = result.txHash;
      void contract.syncPlatformStats().catch(() => {});
      void contract.syncUserData().catch(() => {});
      void fetchTokenBalance();

      unstakeEntry(stakeId);
      addTransaction({
        id: Date.now().toString(),
        type: 'unstake',
        label: `Unstaked ${formatNumber(stake.amount)} FBiT`,
        amount: stake.amount,
        txHash,
        timestamp: Date.now(),
        status: 'success',
        network: selectedNetwork,
      });
      toast.success(`✓ Unstaked ${formatNumber(stake.amount)} FBiT — returned to wallet!`);
    } catch (err: any) {
      console.error('[handleUnstake] error:', err);
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('invalid BigNumberish') || msg.includes('BigNumberish')) {
        toast.error('Transaction failed — please refresh the page and try again.');
        void contract.syncUserData().catch(() => {});
      } else {
        toast.error(sanitizeErrorMessage(err));
      }
    } finally {
      setActionLoading(key, false);
    }
  }, [stakes, contract, unstakeEntry, addTransaction, selectedNetwork, fetchTokenBalance]);

  const handleClaimTeamTarget = useCallback(async (tierIndex: number, tierLabel: string, mode: 'claim' | 'remainder') => {
    if (!checkRateLimit('teamTarget', { maxCalls: 5, windowMs: 60_000 })) {
      toast.error('Too many claim attempts. Please wait a minute.');
      return;
    }
    const key = `team-tier-${tierIndex}`;
    setActionLoading(key, true);
    try {
      if (!contract.isLive) throw new Error('Contract not configured. Set up your deployment addresses to execute on-chain transactions.');
      let paid: number; let txHash: string; let stillOwed = 0;
      if (mode === 'claim') {
        const r = await contract.claimTeamTargetReward(tierIndex);
        paid = r.paid; txHash = r.txHash; stillOwed = Math.max(0, r.amount - r.paid);
      } else {
        const r = await contract.claimTeamTargetRemainder(tierIndex);
        paid = r.paid; txHash = r.txHash; stillOwed = r.remaining;
      }
      void contract.syncPlatformStats().catch(() => {});
      void contract.syncUserData().catch(() => {});
      void fetchTokenBalance();
      if (paid > 0) {
        addTransaction({
          id: Date.now().toString(),
          type: 'team_bonus',
          label: `Team Target Reward · ${tierLabel}: ${formatNumber(paid)} FBiT`,
          amount: paid,
          txHash,
          timestamp: Date.now(),
          status: 'success',
          network: selectedNetwork,
        });
      }
      if (stillOwed > 0) {
        toast.success(
          `🎯 ${tierLabel}: ${formatNumber(paid)} FBiT sent. ${formatNumber(stillOwed)} FBiT is reserved for you and can be collected when the next monthly budget opens.`,
          { duration: 8000 },
        );
      } else {
        toast.success(`🎯 ${tierLabel} — ${formatNumber(paid)} FBiT sent to your wallet!`);
      }
    } catch (err: any) {
      console.error('[handleClaimTeamTarget] error:', err);
      toast.error(sanitizeErrorMessage(err));
      void contract.syncUserData().catch(() => {});
    } finally {
      setActionLoading(key, false);
    }
  }, [contract, addTransaction, selectedNetwork, fetchTokenBalance]);

  if (!address) {
    return (
      <div className="flex flex-col items-center justify-center min-h-[60vh] text-center px-4">
        <div className="w-20 h-20 rounded-2xl bg-linear-to-br from-brand-500/20 to-accent-purple/20 flex items-center justify-center mb-6 animate-float">
          <span className="text-4xl">◈</span>
        </div>
        <h2 className="font-display text-2xl sm:text-3xl font-bold mb-3">Welcome to FutureBit</h2>
        <p className="text-text-secondary max-w-md mb-8">
          Connect your wallet to stake FBiT tokens, earn rewards up to 300% APY, and build your referral network.
        </p>
        <div className="flex flex-wrap justify-center gap-3 mb-8">
          <div className="glass-card text-center py-3 px-6">
            <div className="text-brand-400 font-display font-bold text-lg">{Math.round((platformStats.effectiveAPY || 1000) / 100)}%</div>
            <div className="text-text-muted text-xs mt-0.5">{LOCK_PERIOD.label} · PoS · 10%–300%</div>
          </div>
        </div>
        <div className="flex flex-wrap justify-center gap-4">
          <button
            type="button"
            onClick={() => setConnectGateOpen(true)}
            className="btn-primary text-base px-8 py-3.5"
          >
            Connect Wallet
          </button>
          <Link href="/" className="btn-secondary text-base px-8 py-3.5">
            ← Home
          </Link>
        </div>
      </div>
    );
  }

  return (
    <div className="space-y-6 animate-fade-in">
      {/* Blocked account banner */}
      {userAccount?.isBlocked && (
        <div className="glass-card border border-accent-rose/40 bg-accent-rose/5 flex items-center gap-3 p-4">
          <span className="text-accent-rose text-xl shrink-0">🚫</span>
          <div>
            <p className="font-display font-semibold text-accent-rose text-sm">Account Blocked</p>
            <p className="text-text-muted text-xs mt-0.5">
              Your wallet has been blocked by the platform. Stake, claim, and compound actions are disabled. Contact support if you believe this is an error.
            </p>
          </div>
        </div>
      )}

      {/* Contract setup notice */}
      <ContractSetupNotice />

      {/* Platform Stats */}
      <div className="grid grid-cols-2 md:grid-cols-4 gap-3 sm:gap-4">
        <StatCard label="Total Value Locked"   value={`${formatNumber(platformStats.totalStaked)} FBiT`} icon="◈" accent="brand"
          usdSub={<UsdValue amount={platformStats.totalStaked} priceUsd={fbitPriceUsd} />} />
        <StatCard label="Total Users"          value={formatNumber(platformStats.totalUsers, 0)}          icon="◎" accent="purple" />
        <StatCard label="Reward Pool"          value={`${formatNumber(platformStats.rewardPoolBalance)} FBiT`} icon="⬡" accent="cyan"
          usdSub={<UsdValue amount={platformStats.rewardPoolBalance} priceUsd={fbitPriceUsd} />} />
        <StatCard label="Current APY"          value={`${Math.round((platformStats.effectiveAPY || 1000) / 100)}%`} icon="%" accent="amber" />
      </div>

      {/* User Stats */}
      <div className="grid grid-cols-2 md:grid-cols-4 gap-3 sm:gap-4">
        <div className="glass-card">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Total Staked</p>
          <p className="stat-value text-xl sm:text-2xl md:text-3xl">{formatNumber(totalUserStaked, 8)}</p>
          <p className="text-text-secondary text-xs mt-1">
            FBiT Tokens <UsdValue amount={totalUserStaked} priceUsd={fbitPriceUsd} />
          </p>
        </div>
        <div className="glass-card">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Pending Rewards</p>
          <p className="stat-value text-xl sm:text-2xl md:text-3xl tabular-nums">
            {formatNumber(totalPending, 8)}
          </p>
          <p className="text-text-secondary text-xs mt-1">
            FBiT Accruing <UsdValue amount={totalPending} priceUsd={fbitPriceUsd} />
          </p>
        </div>
        <div className="glass-card">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Total Claimed</p>
          <p className="stat-value text-xl sm:text-2xl md:text-3xl">{formatNumber(totalClaimed, 8)}</p>
          <p className="text-text-secondary text-xs mt-1">
            FBiT Earned <UsdValue amount={totalClaimed} priceUsd={fbitPriceUsd} />
          </p>
        </div>
        <div className="glass-card">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Wallet Balance</p>
          {balanceFetching && tokenBalance === 0 ? (
            <p className="stat-value text-xl sm:text-2xl md:text-3xl text-text-muted animate-pulse">···</p>
          ) : (
            <p className="stat-value text-xl sm:text-2xl md:text-3xl">{formatNumber(tokenBalance, 8)}</p>
          )}
          <p className="text-text-secondary text-xs mt-1">
            FBiT Available <UsdValue amount={tokenBalance} priceUsd={fbitPriceUsd} />
          </p>
        </div>
      </div>

      {/* Referral Stats */}
      <div className="grid grid-cols-2 md:grid-cols-3 gap-3 sm:gap-4">
        <div className="glass-card border border-accent-purple/10 bg-linear-to-br from-accent-purple/5 to-transparent">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">My Referrals</p>
          <p className="font-display font-bold text-2xl sm:text-3xl gradient-text">
            {referralInfo?.totalReferrals ?? userAccount?.referralCount ?? 0}
          </p>
          <p className="text-text-secondary text-xs mt-1">Total referred users</p>
        </div>
        <div className="glass-card border border-accent-cyan/10 bg-linear-to-br from-accent-cyan/5 to-transparent">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Referral Earned</p>
          <p className="font-display font-bold text-2xl sm:text-3xl text-accent-cyan">
            {formatNumber(userAccount?.totalReferralRewards ?? 0, 8)}
          </p>
          <p className="text-text-secondary text-xs mt-1">
            FBiT from referrals <UsdValue amount={userAccount?.totalReferralRewards ?? 0} priceUsd={fbitPriceUsd} />
          </p>
        </div>
        <div className="glass-card col-span-2 md:col-span-1 border border-brand-500/10 bg-linear-to-br from-brand-500/5 to-transparent">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Team Size</p>
          <p className="font-display font-bold text-2xl sm:text-3xl text-brand-400">
            {effectiveTeamSize}
          </p>
          <p className="text-text-secondary text-xs mt-1">Members in your network</p>
        </div>
      </div>

      {/* Active Stakes */}
      <div className="glass-card">
        <div className="flex items-center justify-between mb-4">
          <h3 className="font-display font-semibold text-lg">Active Stakes</h3>
          <span className="text-xs text-text-muted font-display px-2 py-1 rounded-lg bg-surface-800/60 border border-white/5">
            {activeStakes.length} position{activeStakes.length !== 1 ? 's' : ''}
          </span>
        </div>

        {activeStakes.length === 0 ? (
          <div className="text-center py-12 text-text-muted">
            <div className="text-4xl mb-3 opacity-30">◈</div>
            <p className="text-sm">No active stakes — go to <span className="text-brand-400">Stake</span> to begin earning!</p>
          </div>
        ) : (
          <div className="space-y-3">
            {activeStakes.map((stake) => {
              const period = getLockPeriodInfo(stake.lockPeriodIndex);
              const pending = getLiveDisplay(stake);
              const daily = getDailyReward(stake.amount, liveApyBps);
              const isUnlocked = Date.now() / 1000 >= stake.unlockAt;
              const claimable = canClaimRewards(stake.lastClaimAt);
              const nextClaim = getNextClaimLabel(stake.lastClaimAt);

              const claimLoading    = loading[`${stake.id}-claim`];
              const compoundLoading = loading[`${stake.id}-compound`];
              const unstakeLoading  = loading[`${stake.id}-unstake`];
              const anyLoading      = claimLoading || compoundLoading || unstakeLoading;

              return (
                <div key={stake.id} className="rounded-xl bg-surface-800/50 border border-white/5 overflow-hidden">
                  {/* Lock banner */}
                  <div className={`flex items-center gap-2 px-4 py-2 text-xs font-display font-medium ${
                    isUnlocked
                      ? 'bg-brand-500/10 text-brand-400 border-b border-brand-500/10'
                      : 'bg-accent-purple/10 text-accent-purple border-b border-accent-purple/10'
                  }`}>
                    <span>{isUnlocked ? '🔓' : '🔒'}</span>
                    {isUnlocked ? 'Lock expired — tokens ready to unstake' : `Locked · ${getTimeRemaining(stake.unlockAt)} remaining`}
                  </div>

                  <div className="flex flex-col sm:flex-row items-start sm:items-center justify-between p-4 gap-4">
                    {/* Left: stake info */}
                    <div className="flex items-center gap-3">
                      <div className={`w-10 h-10 rounded-xl flex items-center justify-center text-sm font-bold shrink-0 ${
                        isUnlocked ? 'bg-brand-500/20 text-brand-400' : 'bg-accent-purple/20 text-accent-purple'
                      }`}>
                        #{Number(stake.id) + 1}
                      </div>
                      <div>
                        <p className="font-display font-semibold">
                          {formatNumber(stake.amount)} FBiT{' '}
                          <UsdValue amount={stake.amount} priceUsd={fbitPriceUsd} className="text-xs font-normal" />
                        </p>
                        <p className="text-text-muted text-xs">{period.label} lock · {Math.round(liveApyBps / 100)}% APY (live)</p>
                        <p className="text-text-muted text-xs mt-0.5">
                          Per 6h: <span className="text-brand-400 font-mono">+{formatNumber(daily, 8)} FBiT</span>{' '}
                          <UsdValue amount={daily} priceUsd={fbitPriceUsd} />
                        </p>
                      </div>
                    </div>

                    {/* Right: reward + actions */}
                    <div className="flex flex-col sm:items-end gap-3 w-full sm:w-auto">
                      <div className="sm:text-right">
                        {/* Live ticking reward counter */}
                        <div className="flex items-center gap-1.5 sm:justify-end">
                          <span className="w-1.5 h-1.5 rounded-full bg-brand-400 animate-pulse shrink-0" />
                          <p className="text-brand-400 font-mono text-sm font-semibold tabular-nums">
                            +{formatNumber(pending, 8)} FBiT
                          </p>
                        </div>
                        <UsdValue amount={pending} priceUsd={fbitPriceUsd} className="text-[11px]" />
                        {claimable ? (
                          <p className="text-xs text-brand-400/70">Claim available now</p>
                        ) : (
                          <p className="text-xs text-text-muted">
                            Next claim <span className="text-accent-amber font-mono">{nextClaim}</span>
                          </p>
                        )}
                      </div>

                      {/* Action buttons */}
                      <div className="flex gap-2 flex-wrap">
                        <ActionButton
                          label={claimLoading ? 'Claiming…' : claimable ? 'Claim' : `Claim (${nextClaim})`}
                          disabled={!claimable || !!anyLoading || !!userAccount?.isBlocked}
                          loading={claimLoading}
                          onClick={() => handleClaim(stake.id)}
                          variant="brand"
                        />
                        <ActionButton
                          label={compoundLoading ? 'Compounding…' : claimable ? 'Compound' : `Compound (${nextClaim})`}
                          disabled={!claimable || !!anyLoading || !!userAccount?.isBlocked}
                          loading={compoundLoading}
                          onClick={() => handleCompound(stake.id)}
                          variant="cyan"
                        />
                        {isUnlocked ? (
                          <ActionButton
                            label={unstakeLoading ? 'Unstaking…' : 'Unstake'}
                            disabled={!!anyLoading}
                            loading={unstakeLoading}
                            onClick={() => handleUnstake(stake.id)}
                            variant="rose"
                          />
                        ) : (
                          <button type="button" disabled className="px-3 py-1.5 rounded-lg text-xs font-display font-medium bg-surface-900/50 text-text-muted border border-white/5 cursor-not-allowed opacity-40">
                            Locked
                          </button>
                        )}
                      </div>
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Burn & PoS Emission */}
      <BurnEmissionPanel stats={platformStats} network={selectedNetwork} priceUsd={fbitPriceUsd} />

      {/* Team Target Reward */}
      <TeamTargetRewardCard
        downlineStaked={userAccount?.downlineStaked ?? 0}
        ownStaked={userAccount?.totalStaked ?? 0}
        teamSize={effectiveTeamSize}
        claimedTiers={userAccount?.claimedTeamTiers}
        teamRewardClaims={userAccount?.teamRewardClaims}
        liveTiers={platformStats.teamTiers as typeof TEAM_TARGET_TIERS[number][] | undefined}
        priceUsd={fbitPriceUsd}
        loading={loading}
        onClaim={handleClaimTeamTarget}
      />

      {/* Daily Claim Info */}
      <div className="glass-card bg-linear-to-br from-brand-500/5 to-accent-cyan/5 border border-brand-500/10">
        <div className="flex items-start gap-4">
          <div className="w-10 h-10 rounded-xl bg-brand-500/20 flex items-center justify-center text-xl shrink-0">⏱</div>
          <div>
            <h4 className="font-display font-semibold text-sm mb-1">6-Hour Reward Claiming</h4>
            <p className="text-text-muted text-xs leading-relaxed">
              Rewards accrue every second based on your staked amount and APY. Claim once every{' '}
              <span className="text-brand-400 font-medium">6 hours</span> per stake, or use{' '}
              <span className="text-accent-cyan font-medium">Compound</span> to re-stake earnings and accelerate growth.
            </p>
          </div>
        </div>
      </div>

      {/* Transaction History */}
      {transactions.length > 0 && (
        <div className="glass-card">
          <div className="flex items-center justify-between mb-3">
            <h3 className="font-display font-semibold">Transaction History</h3>
            <button
              type="button"
              onClick={() => setShowHistory(v => !v)}
              className="text-xs text-text-muted hover:text-text-secondary font-display transition-colors"
            >
              {showHistory ? 'Hide ▲' : `Show ${transactions.length} ▼`}
            </button>
          </div>
          {showHistory && (
            <div className="space-y-2">
              {transactions.map(tx => (
                <div key={tx.id} className="flex items-center justify-between py-2.5 px-3 rounded-xl bg-surface-800/40 border border-white/5 text-sm">
                  <div className="flex items-center gap-2">
                    <span className={`w-6 h-6 rounded-md flex items-center justify-center text-xs ${
                      tx.type === 'stake'    ? 'bg-brand-500/20 text-brand-400' :
                      tx.type === 'claim'   ? 'bg-accent-cyan/20 text-accent-cyan' :
                      tx.type === 'compound'? 'bg-accent-purple/20 text-accent-purple' :
                      tx.type === 'unstake' ? 'bg-accent-rose/20 text-accent-rose' :
                      'bg-accent-amber/20 text-accent-amber'
                    }`}>
                      {tx.type === 'stake' ? '↓' : tx.type === 'claim' ? '↑' : tx.type === 'compound' ? '↻' : tx.type === 'unstake' ? '↩' : '⚙'}
                    </span>
                    <span className="text-text-secondary text-xs">{tx.label}</span>
                  </div>
                  <div className="text-right">
                    <p className="font-mono text-xs text-text-muted">{new Date(tx.timestamp).toLocaleTimeString()}</p>
                    <a
                      href={getExplorerTxUrl(tx.network, tx.txHash)}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="font-mono text-[10px] text-brand-400/60 hover:text-brand-400 transition-colors"
                      title="View on explorer"
                    >
                      {tx.txHash.slice(0, 14)}… ↗
                    </a>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

// ─── Sub-components ────────────────────────────────────────────────────────────

function ActionButton({
  label, disabled, loading, onClick, variant,
}: {
  label: string;
  disabled: boolean;
  loading?: boolean;
  onClick: () => void;
  variant: 'brand' | 'cyan' | 'rose';
}) {
  const colors = {
    brand: 'bg-brand-500/10 text-brand-400 border-brand-500/20 hover:bg-brand-500/20',
    cyan:  'bg-accent-cyan/10 text-accent-cyan border-accent-cyan/20 hover:bg-accent-cyan/20',
    rose:  'bg-accent-rose/10 text-accent-rose border-accent-rose/20 hover:bg-accent-rose/20',
  };
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={onClick}
      className={`px-3 py-1.5 rounded-lg text-xs font-display font-medium border transition-all flex items-center gap-1 ${
        disabled
          ? 'bg-surface-900/50 text-text-muted border-white/5 cursor-not-allowed opacity-50'
          : colors[variant]
      }`}
    >
      {loading && (
        <svg className="animate-spin h-3 w-3" viewBox="0 0 24 24" fill="none">
          <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4" />
          <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4z" />
        </svg>
      )}
      {label}
    </button>
  );
}

// ─── Team Target Reward Card ───────────────────────────────────────────────────

type TierColor = typeof TEAM_TARGET_TIERS[number]['color'];

const TIER_TEXT: Record<TierColor, string> = {
  amber:  'text-accent-amber',
  slate:  'text-slate-400',
  yellow: 'text-yellow-400',
  cyan:   'text-accent-cyan',
  purple: 'text-accent-purple',
  rose:   'text-accent-rose',
  green:  'text-emerald-400',
  blue:   'text-blue-400',
  gray:   'text-gray-400',
  brand:  'text-brand-400',
};
const TIER_BG: Record<TierColor, string> = {
  amber:  'bg-accent-amber/20',
  slate:  'bg-slate-400/20',
  yellow: 'bg-yellow-400/20',
  cyan:   'bg-accent-cyan/20',
  purple: 'bg-accent-purple/20',
  rose:   'bg-accent-rose/20',
  green:  'bg-emerald-400/20',
  blue:   'bg-blue-400/20',
  gray:   'bg-gray-400/20',
  brand:  'bg-brand-400/20',
};
const TIER_BAR: Record<TierColor, string> = {
  amber:  'bg-accent-amber',
  slate:  'bg-slate-400',
  yellow: 'bg-yellow-400',
  cyan:   'bg-accent-cyan',
  purple: 'bg-accent-purple',
  rose:   'bg-accent-rose',
  green:  'bg-emerald-400',
  blue:   'bg-blue-400',
  gray:   'bg-gray-400',
  brand:  'bg-brand-400',
};

function TeamTargetRewardCard({
  downlineStaked, ownStaked, teamSize, claimedTiers, teamRewardClaims, liveTiers, priceUsd, loading, onClaim,
}: {
  downlineStaked: number;
  ownStaked: number;
  teamSize: number;
  claimedTiers?: boolean[];
  teamRewardClaims?: ({ amount: number; paid: number } | null)[];
  liveTiers?: typeof TEAM_TARGET_TIERS[number][];
  priceUsd: number | null;
  loading: Record<string, boolean>;
  onClaim: (tierIndex: number, tierLabel: string, mode: 'claim' | 'remainder') => void;
}) {
  const tiers = liveTiers ?? TEAM_TARGET_TIERS;
  const claimed = (i: number) => claimedTiers?.[i] === true;
  const record = (i: number) => teamRewardClaims?.[i] ?? null;
  // Owed remainder (claimed but the monthly budget only paid part of it).
  const owed = (i: number) => {
    const r = record(i);
    return r ? Math.max(0, r.amount - r.paid) : 0;
  };
  const reached = (i: number) => downlineStaked >= tiers[i].minTeamStaked;

  const highestReached = (() => {
    for (let i = tiers.length - 1; i >= 0; i--) if (reached(i)) return i;
    return -1;
  })();
  const activeTier = highestReached >= 0 ? tiers[highestReached] : null;
  const nextTier   = highestReached < tiers.length - 1 ? tiers[highestReached + 1] : null;
  const progress   = nextTier ? Math.min(100, (downlineStaked / nextTier.minTeamStaked) * 100) : 100;
  const barColor   = nextTier ? TIER_BAR[nextTier.color] : 'bg-brand-400';
  const progressStyle: React.CSSProperties = { width: `${progress}%` };

  // undefined = the claim records failed to load (RPC hiccup). Never offer Claim
  // then: an already-claimed tier would look unclaimed and the tx would just fail.
  const statusKnown = claimedTiers !== undefined;
  // v5.2: no "own stake ≥ reward" rule. A new claim only needs SOME active stake
  // of your own (any amount); collecting a remainder needs nothing.
  const hasStake = ownStaked > 0;
  const claimable = statusKnown
    ? tiers.map((_, i) => i).filter(i =>
        (reached(i) && !claimed(i)) || (claimed(i) && owed(i) > 0))
    : [];
  const claimedTotal = teamTargetPaidTotal(teamRewardClaims);
  const needsOwnStake = !hasStake && claimable.some(i => !claimed(i));

  return (
    <div className="glass-card bg-linear-to-br from-brand-500/5 to-accent-purple/5 border border-brand-500/10">
      <div className="flex items-center justify-between mb-4 gap-3">
        <div>
          <h3 className="font-display font-semibold text-lg">Team Target Reward</h3>
          <p className="text-text-muted text-xs mt-0.5">
            Reach a team target → get a one-time FBiT reward sent straight to your wallet
          </p>
        </div>
        {activeTier ? (
          <div className={`px-3 py-1.5 rounded-xl text-xs font-display font-bold border shrink-0 ${TIER_BG[activeTier.color]} ${TIER_TEXT[activeTier.color]} border-current/20`}>
            {activeTier.label}
          </div>
        ) : (
          <div className="px-3 py-1.5 rounded-xl text-xs font-display font-medium shrink-0 bg-surface-800/60 text-text-muted border border-white/5">
            No Tier Yet
          </div>
        )}
      </div>

      {/* Stats row */}
      <div className="grid grid-cols-3 gap-3 mb-4">
        <div className="rounded-xl bg-surface-800/40 border border-white/5 p-3">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Team Staked</p>
          <p className="font-display font-bold text-lg">{formatNumber(downlineStaked)}</p>
          <p className="text-text-secondary text-xs mt-0.5">
            FBiT <UsdValue amount={downlineStaked} priceUsd={priceUsd} />
          </p>
        </div>
        <div className="rounded-xl bg-surface-800/40 border border-white/5 p-3">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Team Size</p>
          <p className="font-display font-bold text-lg">{formatNumber(teamSize, 0)}</p>
          <p className="text-text-secondary text-xs mt-0.5">Members</p>
        </div>
        <div className="rounded-xl bg-surface-800/40 border border-white/5 p-3">
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Received</p>
          <p className="font-display font-bold text-lg text-emerald-400">{formatNumber(claimedTotal)}</p>
          <p className="text-text-secondary text-xs mt-0.5">
            FBiT <UsdValue amount={claimedTotal} priceUsd={priceUsd} />
          </p>
        </div>
      </div>

      <p className="text-text-muted text-[11px] mb-4 leading-relaxed">
        Team Staked counts your downline&apos;s stake up to 10 levels deep — your own stake is not included.
        Each tier pays its reward once: target × tier % (e.g. {formatNumber(tiers[0].minTeamStaked)} × {tiers[0].bonusPercentage}% = {formatNumber(teamTargetRewardAmount(tiers[0]))} FBiT).
        Any active stake of your own is enough to claim. At most {TEAM_REWARD_WINDOW_PERCENT}% of the
        reward pool is paid out every {TEAM_REWARD_WINDOW_DAYS} days — if the budget runs short, the rest stays reserved
        for you and can be collected with &quot;Claim remaining&quot; in a later window.
      </p>

      {/* Progress to next tier */}
      {nextTier && (
        <div className="mb-4">
          <div className="flex items-center justify-between text-xs font-display mb-1.5">
            <span className="text-text-muted">Progress to {nextTier.label}</span>
            <span className={`font-mono ${TIER_TEXT[nextTier.color]}`}>
              {formatNumber(downlineStaked)} / {formatNumber(nextTier.minTeamStaked)} FBiT
            </span>
          </div>
          <div className="h-2 rounded-full bg-surface-800 overflow-hidden">
            <div className={`h-full rounded-full transition-all duration-500 ${barColor}`} style={progressStyle} />
          </div>
          <p className="text-text-muted text-xs mt-1">
            Reach {nextTier.label} to receive{' '}
            <span className={`font-semibold ${TIER_TEXT[nextTier.color]}`}>{formatNumber(teamTargetRewardAmount(nextTier))} FBiT</span>{' '}
            directly
          </p>
        </div>
      )}

      {/* Claim banner */}
      {claimable.length > 0 && (
        <div className="mb-4 px-3 py-2.5 rounded-xl bg-emerald-500/10 border border-emerald-500/20 text-xs">
          {needsOwnStake ? (
            <span className="text-accent-amber">You reached a target! Keep an active stake of your own (any amount) to claim it.</span>
          ) : (
            <span className="text-emerald-400 font-medium">🎯 You have {claimable.length} reward{claimable.length > 1 ? 's' : ''} ready to claim below.</span>
          )}
        </div>
      )}

      {/* All tiers */}
      <div className="grid grid-cols-2 sm:grid-cols-5 gap-2">
        {tiers.map((tier, i) => {
          const isClaimed = claimed(i);
          const isReached = reached(i);
          const key = `team-tier-${i}`;
          const amount = teamTargetRewardAmount(tier);
          const rec = record(i);
          const remaining = owed(i);
          const fullyPaid = isClaimed && remaining <= 0;
          const partlyPaid = isClaimed && remaining > 0;
          return (
            <div
              key={tier.tier}
              className={`rounded-lg p-2 text-center border transition-all ${
                isClaimed
                  ? 'bg-emerald-500/10 border-emerald-500/20 text-emerald-400'
                  : isReached
                  ? `${TIER_BG[tier.color]} ${TIER_TEXT[tier.color]} border-current/30`
                  : 'bg-surface-800/30 border-white/5 text-text-muted opacity-60'
              }`}
            >
              <p className="text-[10px] font-display font-bold leading-tight">{tier.label}</p>
              <p className="text-[9px] text-text-muted mt-0.5">{formatNumber(tier.minTeamStaked)} team</p>
              <p className="text-[11px] font-mono font-semibold mt-0.5">{formatNumber(amount)} FBiT</p>
              {fullyPaid ? (
                <p className="text-[10px] font-display mt-1">✓ Received</p>
              ) : partlyPaid ? (
                <>
                  <p className="text-[9px] text-text-muted mt-0.5">
                    Paid {formatNumber(rec?.paid ?? 0)} / {formatNumber(rec?.amount ?? amount)}
                  </p>
                  <button
                    type="button"
                    disabled={!!loading[key]}
                    onClick={() => onClaim(i, tier.label, 'remainder')}
                    className="mt-1 w-full px-2 py-1 rounded-md text-[10px] font-display font-semibold bg-amber-500/20 text-amber-300 border border-amber-500/30 hover:bg-amber-500/30 disabled:opacity-40 disabled:cursor-not-allowed"
                  >
                    {loading[key] ? 'Claiming…' : 'Claim remaining'}
                  </button>
                </>
              ) : isReached ? (
                <>
                  <button
                    type="button"
                    disabled={!hasStake || !statusKnown || !!loading[key]}
                    onClick={() => onClaim(i, tier.label, 'claim')}
                    className="mt-1 w-full px-2 py-1 rounded-md text-[10px] font-display font-semibold bg-emerald-500/20 text-emerald-300 border border-emerald-500/30 hover:bg-emerald-500/30 disabled:opacity-40 disabled:cursor-not-allowed"
                  >
                    {loading[key] ? 'Claiming…' : statusKnown ? 'Claim' : 'Checking…'}
                  </button>
                  {statusKnown && !hasStake && <p className="text-[9px] text-accent-amber mt-0.5">Stake any amount to claim</p>}
                </>
              ) : (
                <p className="text-[10px] mt-1">{tier.bonusPercentage}% of target</p>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}

function BurnEmissionPanel({ stats, network, priceUsd }: { stats: PlatformStats; network: string; priceUsd: number | null }) {
  const posApy = Math.round((stats.effectiveAPY || 1000) / 100);
  const feeRate = (stats.burnBps ?? 0) / 100;
  const colClass = 'md:grid-cols-5';

  return (
    <div className="glass-card bg-linear-to-r from-accent-rose/5 to-accent-amber/5 border border-accent-rose/10">
      <div className="flex items-center gap-2 mb-3">
        <span className="text-accent-rose text-lg">🔥</span>
        <h3 className="font-display font-semibold text-sm uppercase tracking-wider text-text-secondary">
          Burn & PoS Emission
        </h3>
      </div>
      <div className={`grid grid-cols-2 gap-4 ${colClass}`}>
        <div>
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Total Burned</p>
          <p className="font-display font-bold text-accent-rose text-lg sm:text-xl">{formatNumber(stats.totalBurned, 8)}</p>
          <p className="text-text-secondary text-xs mt-0.5">
            FBiT permanently destroyed on-chain <UsdValue amount={stats.totalBurned} priceUsd={priceUsd} />
          </p>
          {stats.stakingBurned != null && (stats.otherBurned ?? 0) > 0 && (
            <p className="text-text-muted text-[11px] mt-1 leading-snug">
              Claims / compounds: {formatNumber(stats.stakingBurned, 2)}<br />
              Other on-chain burns: {formatNumber(stats.otherBurned ?? 0, 2)}
            </p>
          )}
        </div>
        <div>
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Burn Rate</p>
          <p className="font-display font-bold text-accent-amber text-lg sm:text-xl">{feeRate}%</p>
          <p className="text-text-secondary text-xs mt-0.5">Burned from user reward on claim / compound</p>
        </div>
        <div>
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Annual Emission</p>
          <p className="font-display font-bold text-brand-400 text-lg sm:text-xl">{formatNumber(stats.annualEmission)}</p>
          <p className="text-text-secondary text-xs mt-0.5">
            FBiT / year <UsdValue amount={stats.annualEmission} priceUsd={priceUsd} />
          </p>
        </div>
        <div>
          <p className="text-text-muted text-xs font-display uppercase tracking-wider mb-1">Current APY</p>
          <p className="font-display font-bold text-lg sm:text-xl text-accent-cyan">
            {posApy}%
          </p>
          <p className="text-text-secondary text-xs mt-0.5">PoS · 10%–300% range</p>
        </div>
      </div>
    </div>
  );
}

function StatCard({ label, value, icon, accent, usdSub }: { label: string; value: string; icon: string; accent: string; usdSub?: React.ReactNode }) {
  const colors: Record<string, string> = {
    brand:  'from-brand-500/20 to-brand-500/5 text-brand-400 border-brand-500/10',
    purple: 'from-accent-purple/20 to-accent-purple/5 text-accent-purple border-accent-purple/10',
    cyan:   'from-accent-cyan/20 to-accent-cyan/5 text-accent-cyan border-accent-cyan/10',
    amber:  'from-accent-amber/20 to-accent-amber/5 text-accent-amber border-accent-amber/10',
  };
  return (
    <div className={`glass-card bg-linear-to-br ${colors[accent]} border`}>
      <div className="flex items-center justify-between mb-2">
        <span className="text-xs text-text-muted font-display uppercase tracking-wider">{label}</span>
        <span className="text-lg opacity-50">{icon}</span>
      </div>
      <p className="font-display font-bold text-base sm:text-xl md:text-2xl truncate">{value}</p>
      {usdSub && <p className="text-[11px] mt-0.5">{usdSub}</p>}
    </div>
  );
}

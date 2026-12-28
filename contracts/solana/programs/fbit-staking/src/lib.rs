use anchor_lang::prelude::*;
use anchor_lang::Discriminator;
use anchor_spl::token::{self, Token, TokenAccount, Transfer, Mint, Burn};

declare_id!("8AYv6AAqYxHzLxARsFRsqGSbhDuEmbnsGoLExpdcP4pp");

// ===== CONSTANTS =====
pub const MAX_REFERRAL_LEVELS: usize = 10;
pub const REFERRAL_PERCENTAGES: [u64; 10] = [25, 50, 125, 150, 200, 325, 350, 425, 550, 800];
pub const SECONDS_PER_DAY: i64 = 86400;
pub const CLAIM_INTERVAL: i64 = 21600;           // 6 hours (4 intervals/day)
pub const LOCK_PERIODS: [u64; 1] = [30];
pub const DEFAULT_APY: [u64; 1] = [1_000]; // 10% — PoS minimum
pub const PLATFORM_FEE_BPS:  u64 = 1;      // 0.01% — applies always, including after renouncement (routes to fee_recipient instead of authority)
pub const BURN_BPS:          u64 = 1000;   // 10% burn on every claim/compound (initialize()-only default; live burn_bps is force-set to CLAIM_BURN_BPS below, see claim_rewards/compound_rewards)

// ── Claim/compound-time recurring referral passive income (separate from the
// one-time 10-level referral paid on stake() — see REFERRAL_PERCENTAGES above).
// Reverse-weighted vs. the stake-time table: the direct referrer (level 1) earns
// the most here, tapering off through level 5; levels 6-10 earn nothing from this
// layer. Entirely carved out of the claiming user's own after-fee reward (never
// drawn from the reward pool beyond what a claim already costs it), so it cannot
// shorten the emission-reserve runway — it only changes how a claim's existing
// cost is split between {burn, referral, user}.
pub const CLAIM_REFERRAL_LEVELS: usize = 5;
pub const CLAIM_REFERRAL_BPS: [u64; CLAIM_REFERRAL_LEVELS] = [300, 250, 200, 150, 100]; // 3%, 2.5%, 2%, 1.5%, 1% = 10% max
pub const CLAIM_REFERRAL_TOTAL_BPS: u64 = 1000; // sum of CLAIM_REFERRAL_BPS — kept as a named constant for the leftover-share math
pub const CLAIM_BURN_BPS: u64 = 500; // 5% — the live burn_bps is force-set to this in claim_rewards/compound_rewards (set_burn_bps is permanently disabled post-renouncement)
pub const MAX_APY_BPS:       u64 = 30_000; // 300% max APY (safety ceiling)
pub const MIN_FUND_LAMPORTS:  u64 = 100_000_000;                      // 0.1 FBiT  (9 decimals)
pub const MAX_FUND_LAMPORTS:  u64 = 250_000_000 * 1_000_000_000;     // 250 M FBiT
pub const MIN_STAKE_LAMPORTS: u64 = 100_000_000;                      // 0.1 FBiT minimum per stake
pub const MAX_STAKE_LAMPORTS: u64 = 250_000_000 * 1_000_000_000;     // 250 M FBiT maximum per stake

// Default team target tier thresholds (9 decimals = multiply by 10^9).
// Bronze starts at 50K FBiT; Titan tops out at 100M FBiT (40% of the 250M fixed
// supply) — very ambitious, but reachable as reward emission and secondary-market
// circulation grow over time, unlike a naive 250M top tier which would require
// staking the entire fixed supply (impossible: liquidity + reserve alone already
// account for 247M of it, permanently outside user wallets).
// Tier 1: 50K tokens → 2%  …  Tier 10: 100M tokens → 10%
// v5.2 tier table: targets doubled, bonus % halved (each tier's reward amount is
// unchanged, e.g. Tier 1: 100,000 × 1% = 1,000 FBiT). The platform is renounced,
// so set_team_target_tier can no longer run; apply_team_tier_table() writes this
// fixed table into the Platform account instead.
pub const DEFAULT_TEAM_MIN_STAKED: [u64; 10] = [
    100_000_u64     * 1_000_000_000,   //  100 K
    200_000_u64     * 1_000_000_000,   //  200 K
    500_000_u64     * 1_000_000_000,   //  500 K
    1_000_000_u64   * 1_000_000_000,   //    1 M
    2_000_000_u64   * 1_000_000_000,   //    2 M
    5_000_000_u64   * 1_000_000_000,   //    5 M
    10_000_000_u64  * 1_000_000_000,   //   10 M
    20_000_000_u64  * 1_000_000_000,   //   20 M
    40_000_000_u64  * 1_000_000_000,   //   40 M
    200_000_000_u64 * 1_000_000_000,   //  200 M
];
pub const DEFAULT_TEAM_BONUS_BPS: [u64; 10] = [100, 150, 200, 250, 300, 350, 375, 425, 450, 500];

// Default per-level referral percentages in BPS (same as the original constants).
// Stored on Platform so admin can update them without redeploying the contract.
pub const DEFAULT_REFERRAL_PERCENTAGES: [u64; 10] = [25, 50, 125, 150, 200, 325, 350, 425, 550, 800];
// Maximum total referral BPS across all 10 levels combined (safety ceiling: 50% of staked amount).
pub const MAX_TOTAL_REFERRAL_BPS: u64 = 5_000;

// ── Team Target Reward safety limits (v5) ─────────────────────────────────────
// One downline stake counts toward up to 10 ancestors at once, so one-time tier
// rewards could otherwise pay out several times the stake that triggered them
// (and a single large staker alone can push 10 uplines over the high tiers).
// This limit keeps the reward pool — which also funds every staker's APY — safe
// no matter how the team tree is shaped (v5.2 dropped the second limit, the
// "own stake ≥ reward" rule, at the owner's request):
/// Every 30 days at most this share of the reward pool can be paid as Team Target
/// Rewards, across all users. What doesn't fit stays owed and is paid in a later
/// window (claim_team_target_remainder) — an entitlement is never lost.
pub const TEAM_REWARD_WINDOW_SECS: i64 = 30 * SECONDS_PER_DAY;
pub const TEAM_REWARD_WINDOW_BPS:  u64 = 500; // 5% of the pool per window

// ===== HELPER =====

/// PoS dynamic APY in BPS: annual_emission / total_staked * 10_000, clamped 1000–30000 (10%–300%).
/// Falls back to `fallback_apy` when emission or total_staked is 0.
fn get_effective_apy_bps(platform: &Platform, fallback_apy: u64) -> u64 {
    if platform.annual_emission > 0 && platform.total_staked > 0 {
        let apy = (platform.annual_emission as u128)
            .saturating_mul(10_000)
            / (platform.total_staked as u128);
        (apy.max(1_000).min(30_000)) as u64
    } else {
        // Fallback is also clamped to PoS range (10%–300%)
        fallback_apy.max(1_000).min(30_000)
    }
}

/// Downline-only team stake used for the Team Target Reward. `team_total_staked`
/// has always been "own stake + downline" (stake/compound/unstake apply every
/// own-stake change to both `total_staked` and `team_total_staked` in lockstep),
/// so subtracting `total_staked` leaves exactly the downline's contribution —
/// no migration of existing accounts needed. Saturating: legacy drift can only
/// ever make this undercount, never overcount.
fn downline_staked(user_account: &UserAccount) -> u64 {
    user_account.team_total_staked.saturating_sub(user_account.total_staked)
}

/// Team Target Reward for one tier: a one-time, direct FBiT payout equal to the
/// tier's on-chain bonus % (team_tier_bonus_bps) applied to the tier's own
/// threshold (team_tier_min_staked) — e.g. Tier 1: 50,000 × 2% = 1,000 FBiT.
fn team_target_reward_amount(platform: &Platform, tier: usize) -> u64 {
    let r = (platform.team_tier_min_staked[tier] as u128)
        .saturating_mul(platform.team_tier_bonus_bps[tier] as u128)
        / 10_000u128;
    r.min(u64::MAX as u128) as u64
}

/// Records the first moment v5 code ran (idempotent). Called by every instruction
/// that touches team stake, so whichever runs first after the upgrade sets it.
fn mark_v5_active(platform: &mut Platform, now: i64) {
    if platform.v5_activated_at == 0 {
        platform.v5_activated_at = now;
    }
    apply_team_tier_table(platform);
}

/// Writes the fixed v5.2 tier table into the Platform account if it differs
/// (idempotent; a no-op once applied). Takes no input, so nobody can set other values.
fn apply_team_tier_table(platform: &mut Platform) {
    if platform.team_tier_min_staked != DEFAULT_TEAM_MIN_STAKED {
        platform.team_tier_min_staked = DEFAULT_TEAM_MIN_STAKED;
    }
    if platform.team_tier_bonus_bps != DEFAULT_TEAM_BONUS_BPS {
        platform.team_tier_bonus_bps = DEFAULT_TEAM_BONUS_BPS;
    }
}

/// Takes up to `want` from the current Team Target budget window and the pool's
/// bookkeeping; returns what may be paid now (possibly 0). Opens a fresh window —
/// budget = TEAM_REWARD_WINDOW_BPS of the pool at that moment — when none is open
/// or the last one is TEAM_REWARD_WINDOW_SECS old. The caller transfers the tokens.
fn take_team_reward_budget(platform: &mut Platform, want: u64, now: i64) -> u64 {
    if platform.team_window_start == 0
        || now >= platform.team_window_start.saturating_add(TEAM_REWARD_WINDOW_SECS)
    {
        platform.team_window_start  = now;
        platform.team_window_budget = ((platform.reward_pool_balance as u128)
            * TEAM_REWARD_WINDOW_BPS as u128 / 10_000u128) as u64;
        platform.team_window_paid   = 0;
    }
    let available = platform.team_window_budget
        .saturating_sub(platform.team_window_paid)
        .min(platform.reward_pool_balance);
    let pay = want.min(available);
    platform.team_window_paid        = platform.team_window_paid.saturating_add(pay);
    platform.team_rewards_paid_total = platform.team_rewards_paid_total.saturating_add(pay);
    platform.reward_pool_balance     = platform.reward_pool_balance - pay; // pay ≤ pool
    pay
}

/// Walks the caller's TRUE on-chain upline (up to MAX_REFERRAL_LEVELS) through
/// `remaining`, where level N's UserAccount PDA sits at index N * `stride`
/// (stride 2 = [UserAccount, reward ATA] pairs, stride 1 = UserAccounts only).
/// Returns the verified (remaining-index, ancestor wallet) list, nearest first.
///
/// MANDATORY: every ancestor that exists must be supplied, in order — a missing
/// or substituted account fails the whole instruction. This is what keeps
/// team_total_staked consistent between stake / compound / unstake: a client can
/// no longer skip the upline on one side (e.g. unstake without the decrement)
/// to inflate or deflate anyone's Team Target progress.
///
/// The chain ends normally at: no referrer, a self-reference, MAX_REFERRAL_LEVELS,
/// or an ancestor whose UserAccount PDA no longer exists (closed). The closed
/// case is only accepted when the supplied key IS that ancestor's canonical PDA,
/// so it cannot be faked to cut the chain short.
fn verified_upline<'info>(
    remaining: &[AccountInfo<'info>],
    stride: usize,
    first_referrer: Option<Pubkey>,
    self_key: Pubkey,
    program_id: &Pubkey,
) -> Result<Vec<(usize, Pubkey)>> {
    let mut out: Vec<(usize, Pubkey)> = Vec::with_capacity(MAX_REFERRAL_LEVELS);
    let mut cur = first_referrer;
    for level in 0..MAX_REFERRAL_LEVELS {
        let Some(expected) = cur else { break; };
        // Stop at the caller or at any ancestor already visited: a referral cycle
        // must never credit/pay the same wallet twice, and the client's walkUpline
        // stops at the same point, so both sides always agree on the chain length.
        if expected == self_key || out.iter().any(|(_, k)| *k == expected) { break; }

        let idx = level * stride;
        require!(idx + stride <= remaining.len(), StakingError::IncompleteUplineChain);
        let ai = &remaining[idx];

        if ai.owner != program_id {
            // Not a live program account — only acceptable as the genuine (closed)
            // PDA of this ancestor, which legitimately ends the chain.
            let (pda, _) = Pubkey::find_program_address(&[b"user", expected.as_ref()], program_id);
            require_keys_eq!(ai.key(), pda, StakingError::IncompleteUplineChain);
            break;
        }

        // Raw fixed-offset read (no full Borsh decode — keeps the 10-level walk cheap
        // in compute units). UserAccount layout after the 8-byte discriminator:
        //   owner [8..40] · total_staked/rewards/referral_rewards [40..64] ·
        //   referrer Option<Pubkey>: tag [64], key [65..97] when tag == 1.
        let next = {
            let data = ai.try_borrow_data().map_err(|_| error!(StakingError::InvalidUplineAccount))?;
            require!(data.len() >= 97 && data[..8] == UserAccount::DISCRIMINATOR, StakingError::InvalidUplineAccount);
            let owner = Pubkey::new_from_array(data[8..40].try_into().unwrap());
            require_keys_eq!(owner, expected, StakingError::InvalidUplineAccount);
            match data[64] {
                0 => None,
                1 => Some(Pubkey::new_from_array(data[65..97].try_into().unwrap())),
                _ => return err!(StakingError::InvalidUplineAccount),
            }
        };
        out.push((idx, expected));
        cur = next;
    }
    Ok(out)
}

/// Adds (`subtract == false`) or saturating-subtracts `delta` to a verified upline
/// UserAccount's team_total_staked in place, without a full Borsh decode/encode
/// (compute-unit saving for the 10-level walks). Offset: after the Option<Pubkey>
/// referrer (ends at 65 if None, 97 if Some) come referral_count u64, is_blocked
/// bool, registered_at i64, team_size u64 → team_total_staked at +25.
/// Only call on accounts returned by verified_upline (already identity-checked).
fn adjust_team_total_staked(ai: &AccountInfo, delta: u64, subtract: bool) -> Result<()> {
    let mut data = ai.try_borrow_mut_data().map_err(|_| error!(StakingError::InvalidUplineAccount))?;
    let after_referrer = match data[64] { 0 => 65usize, 1 => 97usize, _ => return err!(StakingError::InvalidUplineAccount) };
    let off = after_referrer + 25;
    require!(data.len() >= off + 8, StakingError::InvalidUplineAccount);
    let cur = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
    let new = if subtract { cur.saturating_sub(delta) } else { cur.saturating_add(delta) };
    data[off..off + 8].copy_from_slice(&new.to_le_bytes());
    Ok(())
}

/// Soft check that `ai` is `owner`'s token account for `mint` (classic SPL layout).
fn is_reward_ata_of(ai: &AccountInfo, mint: &Pubkey, owner: &Pubkey) -> bool {
    if ai.owner != &token::ID { return false; }
    match ai.try_borrow_data() {
        Ok(d) if d.len() >= 64 => {
            let ata_mint: [u8; 32]  = d[0..32].try_into().unwrap();
            let ata_owner: [u8; 32] = d[32..64].try_into().unwrap();
            Pubkey::from(ata_mint) == *mint && Pubkey::from(ata_owner) == *owner
        }
        _ => false,
    }
}

// ===== PROGRAM =====

#[program]
pub mod fbit_staking {
    use super::*;

    // ─────────────────────────────────────────────────────────────────────────────
    // PLATFORM
    // ─────────────────────────────────────────────────────────────────────────────

    pub fn initialize(ctx: Context<Initialize>, reward_rate: u64, referral_reward_rate: u64) -> Result<()> {
        let p = &mut ctx.accounts.platform;
        p.authority            = ctx.accounts.authority.key();
        p.reward_token_mint    = ctx.accounts.reward_token_mint.key();
        p.stake_token_mint     = ctx.accounts.stake_token_mint.key();
        p.reward_rate          = reward_rate;
        p.referral_reward_rate = referral_reward_rate;
        p.total_staked         = 0;
        p.total_users          = 0;
        p.reward_pool_balance  = 0;
        p.is_paused            = false;
        p.base_apy             = DEFAULT_APY;
        // Team Target Bonus tiers
        p.team_tier_min_staked = DEFAULT_TEAM_MIN_STAKED;
        p.team_tier_bonus_bps  = DEFAULT_TEAM_BONUS_BPS;
        p.bump                 = ctx.bumps.platform;
        p.total_burned         = 0;
        // halving_epoch / halving_start_time: unused — kept only for backward-compatible
        // account byte-layout with the currently deployed v1 program (see Platform struct).
        p.halving_epoch        = 0;
        p.halving_start_time   = Clock::get()?.unix_timestamp;
        // Renouncement (inactive at launch)
        p.is_renounced         = false;
        p.fee_recipient        = Pubkey::default();
        p.total_fees_collected = 0;
        // Auto-emission reserve
        p.total_reserve           = 0;
        p.total_emission_released = 0;
        p.emission_start_time     = 0;
        p.last_release_time       = 0;
        // Settable emission & burn rate
        p.annual_emission = 0;
        p.burn_bps        = BURN_BPS; // default 10%
        // Per-level referral percentages (updatable by admin)
        p.referral_percentages = DEFAULT_REFERRAL_PERCENTAGES;
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // AUTO-EMISSION RESERVE
    // ─────────────────────────────────────────────────────────────────────────────

    /// Admin: deposit tokens into the long-term reserve vault.
    /// Starts the emission clock on first deposit.
    pub fn deposit_reserve(ctx: Context<DepositReserve>, amount: u64) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(amount >= MIN_FUND_LAMPORTS, StakingError::BelowMinDeposit);
        require!(amount <= MAX_FUND_LAMPORTS, StakingError::AboveMaxDeposit);

        token::transfer(CpiContext::new(ctx.accounts.token_program.to_account_info(), Transfer {
            from:      ctx.accounts.funder_token_account.to_account_info(),
            to:        ctx.accounts.reserve_vault.to_account_info(),
            authority: ctx.accounts.authority.to_account_info(),
        }), amount)?;

        // Start emission clock on first deposit
        if ctx.accounts.platform.emission_start_time == 0 {
            let now = Clock::get()?.unix_timestamp;
            ctx.accounts.platform.emission_start_time = now;
            ctx.accounts.platform.last_release_time   = now;
        }

        ctx.accounts.platform.total_reserve =
            ctx.accounts.platform.total_reserve.checked_add(amount).unwrap();

        emit!(ReserveDeposited {
            authority:     ctx.accounts.authority.key(),
            amount,
            total_reserve: ctx.accounts.platform.total_reserve,
        });
        Ok(())
    }

    /// Permissionless: release accumulated emission from reserve into reward pool.
    /// Anyone can call — the math determines how much is available.
    ///
    /// Uses an INCREMENTAL clock (`last_release_time`) rather than measuring from
    /// `emission_start_time` on every call. This stays correct even if `annual_emission`
    /// is changed mid-flight (via `set_annual_emission`): applying the *current* rate
    /// retroactively across the *entire* elapsed history (the old formula) would compute
    /// a lower "should have released by now" total than what was already released under
    /// a higher prior rate — permanently blocking further releases. Measuring only the
    /// time since the last release avoids this: each call only ever applies the current
    /// rate to the time elapsed since it was last checked, regardless of how many rate
    /// changes happened in between.
    pub fn release_emission(ctx: Context<ReleaseEmission>) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);

        let annual = ctx.accounts.platform.annual_emission;
        require!(annual > 0, StakingError::AnnualEmissionNotSet);
        require!(ctx.accounts.platform.emission_start_time > 0, StakingError::ReserveNotFunded);
        require!(ctx.accounts.platform.total_reserve > 0, StakingError::ReserveNotFunded);

        let now       = Clock::get()?.unix_timestamp;
        let elapsed   = (now - ctx.accounts.platform.last_release_time).max(0) as u64;
        let secs_year = 365u64 * 86_400;

        // Use u128 to prevent overflow: annual (up to 8e14) * elapsed (up to ~1e10)
        // = ~8e24 which exceeds u64::MAX (1.8e19).
        let release_amount: u64 = {
            let t = (annual as u128)
                .saturating_mul(elapsed as u128)
                .checked_div(secs_year as u128)
                .unwrap_or(u128::MAX);
            t.min(ctx.accounts.platform.total_reserve as u128) as u64
        };
        require!(release_amount > 0, StakingError::NoEmissionAvailable);

        let bump   = ctx.accounts.platform.bump;
        let seeds  = &[b"platform".as_ref(), &[bump]];
        let signer = &[&seeds[..]];

        token::transfer(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            Transfer {
                from:      ctx.accounts.reserve_vault.to_account_info(),
                to:        ctx.accounts.reward_vault.to_account_info(),
                authority: ctx.accounts.platform.to_account_info(),
            },
            signer,
        ), release_amount)?;

        ctx.accounts.platform.total_reserve =
            ctx.accounts.platform.total_reserve.checked_sub(release_amount).unwrap();
        ctx.accounts.platform.total_emission_released =
            ctx.accounts.platform.total_emission_released.checked_add(release_amount).unwrap();
        ctx.accounts.platform.reward_pool_balance =
            ctx.accounts.platform.reward_pool_balance.checked_add(release_amount).unwrap();
        ctx.accounts.platform.last_release_time = now;

        emit!(EmissionReleased {
            amount:         release_amount,
            total_released: ctx.accounts.platform.total_emission_released,
            remaining:      ctx.accounts.platform.total_reserve,
        });
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // POOL FUNDING
    // ─────────────────────────────────────────────────────────────────────────────

    pub fn fund_reward_pool(ctx: Context<FundRewardPool>, amount: u64) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(amount >= MIN_FUND_LAMPORTS, StakingError::BelowMinDeposit);
        require!(amount <= MAX_FUND_LAMPORTS, StakingError::AboveMaxDeposit);

        token::transfer(CpiContext::new(ctx.accounts.token_program.to_account_info(), Transfer {
            from:      ctx.accounts.funder_token_account.to_account_info(),
            to:        ctx.accounts.reward_vault.to_account_info(),
            authority: ctx.accounts.authority.to_account_info(),
        }), amount)?;

        ctx.accounts.platform.reward_pool_balance =
            ctx.accounts.platform.reward_pool_balance.checked_add(amount).unwrap();

        emit!(RewardPoolFunded {
            authority: ctx.accounts.authority.key(), amount,
            total_pool: ctx.accounts.platform.reward_pool_balance,
        });
        Ok(())
    }

    /// Admin: withdraw tokens from the reward vault back to admin's token account.
    /// Used for emergency recovery or pre-launch corrections.
    /// Not allowed after ownership is renounced.
    pub fn refund_reward_pool(ctx: Context<RefundRewardPool>, amount: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(!ctx.accounts.platform.is_renounced, StakingError::AlreadyRenounced);
        require!(amount > 0, StakingError::InvalidAmount);
        require!(ctx.accounts.platform.reward_pool_balance >= amount, StakingError::InsufficientRewardPool);

        let bump   = ctx.accounts.platform.bump;
        let seeds  = &[b"platform".as_ref(), &[bump]];
        let signer = &[&seeds[..]];

        token::transfer(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            Transfer {
                from:      ctx.accounts.reward_vault.to_account_info(),
                to:        ctx.accounts.authority_token_account.to_account_info(),
                authority: ctx.accounts.platform.to_account_info(),
            },
            signer,
        ), amount)?;

        ctx.accounts.platform.reward_pool_balance =
            ctx.accounts.platform.reward_pool_balance.checked_sub(amount).unwrap();

        emit!(RewardPoolRefunded {
            authority:  ctx.accounts.authority.key(),
            amount,
            remaining:  ctx.accounts.platform.reward_pool_balance,
        });
        Ok(())
    }

    pub fn register_user(ctx: Context<RegisterUser>, referrer: Option<Pubkey>) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);

        // Non-admin users MUST supply a referrer pubkey.
        let is_admin = ctx.accounts.owner.key() == ctx.accounts.platform.authority;
        let has_referrer = referrer.is_some();
        require!(has_referrer || is_admin, StakingError::ReferrerRequired);

        if let Some(ref_key) = referrer {
            require!(ref_key != ctx.accounts.owner.key(), StakingError::SelfReferral);

            // The referrer must be a real, already-active staker (total_staked > 0) —
            // enforces "only users who have staked can refer new users", and as a direct
            // consequence makes a circular referrer chain (A→B, B→A) impossible: a
            // referrer must have registered AND staked strictly before their referee
            // registers, so no cycle can ever close. This closes the self-dealing exploit
            // in stake()'s referral-chain walk, where an attacker could otherwise craft a
            // cyclic referrer graph and have their own stake pay referral rewards back to
            // themselves across alternating levels.
            let ref_ai = &ctx.accounts.referrer_account;
            // referrer_account must be the referrer's own UserAccount PDA — re-derive it
            // on-chain rather than trusting the caller. (Comparing ref_ai.key() directly
            // to ref_key was wrong: a PDA never equals the wallet pubkey it's derived
            // from, so that check failed unconditionally for every legitimate referral.)
            let (expected_ref_pda, _) = Pubkey::find_program_address(&[b"user", ref_key.as_ref()], ctx.program_id);
            require!(ref_ai.key() == expected_ref_pda, StakingError::ReferrerMismatch);
            require!(ref_ai.owner == ctx.program_id, StakingError::ReferrerNotActive);
            let data = ref_ai.try_borrow_data().map_err(|_| error!(StakingError::ReferrerNotActive))?;
            require!(data.len() > 8, StakingError::ReferrerNotActive);
            let mut slice: &[u8] = &data[8..];
            let referrer_user = UserAccount::deserialize(&mut slice)
                .map_err(|_| error!(StakingError::ReferrerNotActive))?;
            require!(referrer_user.owner == ref_key, StakingError::ReferrerMismatch);
            require!(referrer_user.total_staked > 0, StakingError::ReferrerNotActive);
        }

        let user = &mut ctx.accounts.user_account;
        user.owner                  = ctx.accounts.owner.key();
        user.total_staked           = 0;
        user.total_rewards_earned   = 0;
        user.total_referral_rewards = 0;
        user.referrer               = referrer;
        user.referral_count         = 0;
        user.is_blocked             = false;
        user.registered_at          = Clock::get()?.unix_timestamp;
        user.team_size              = 0;
        user.team_total_staked      = 0;
        user.stake_count            = 0;
        user.bump                   = ctx.bumps.user_account;

        ctx.accounts.platform.total_users =
            ctx.accounts.platform.total_users.checked_add(1).unwrap();

        emit!(UserRegistered { user: ctx.accounts.owner.key(), referrer, timestamp: Clock::get()?.unix_timestamp });
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // STAKING  (1 % platform fee on every operation)
    // ─────────────────────────────────────────────────────────────────────────────

    pub fn stake<'info>(ctx: Context<'_, '_, '_, 'info, Stake<'info>>, amount: u64, lock_period_index: u8) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(!ctx.accounts.user_account.is_blocked, StakingError::UserBlocked);
        require!(amount >= MIN_STAKE_LAMPORTS, StakingError::BelowMinStake);
        require!(amount <= MAX_STAKE_LAMPORTS, StakingError::AboveMaxStake);
        require!((lock_period_index as usize) < 1, StakingError::InvalidLockPeriod);

        let now        = Clock::get()?.unix_timestamp;
        let lock_days  = LOCK_PERIODS[lock_period_index as usize];
        let unlock_at  = now + (lock_days as i64 * SECONDS_PER_DAY);
        // PoS: store current dynamic APY for display (actual reward uses live APY at claim time)
        let apy = get_effective_apy_bps(&ctx.accounts.platform, ctx.accounts.platform.base_apy[lock_period_index as usize]);
        let _referrer  = ctx.accounts.user_account.referrer;
        let ref_rate   = ctx.accounts.platform.referral_reward_rate;

        // Platform fee (0.01%) — applies always, whether renounced or not. Routes to
        // admin_stake_account, which resolves to the authority's ATA normally or
        // the fee_recipient's ATA after renouncement (see Stake account constraints).
        let fee           = amount.checked_mul(PLATFORM_FEE_BPS).unwrap().checked_div(10_000).unwrap();
        let staked_amount = amount.checked_sub(fee).unwrap();

        let tp = ctx.accounts.token_program.to_account_info();
        let user_ta = ctx.accounts.user_token_account.to_account_info();
        let owner_ai = ctx.accounts.owner.to_account_info();

        if fee > 0 {
            token::transfer(CpiContext::new(tp.clone(), Transfer {
                from: user_ta.clone(), to: ctx.accounts.admin_stake_account.to_account_info(), authority: owner_ai.clone(),
            }), fee)?;
            if ctx.accounts.platform.is_renounced {
                ctx.accounts.platform.total_fees_collected =
                    ctx.accounts.platform.total_fees_collected.checked_add(fee).unwrap();
            }
        }
        token::transfer(CpiContext::new(tp, Transfer {
            from: user_ta, to: ctx.accounts.stake_vault.to_account_info(), authority: owner_ai,
        }), staked_amount)?;

        let se = &mut ctx.accounts.stake_entry;
        se.owner             = ctx.accounts.owner.key();
        se.amount            = staked_amount;
        se.lock_period_index = lock_period_index;
        se.staked_at         = now;
        se.unlock_at         = unlock_at;
        se.last_claim_at     = now;
        se.total_claimed     = 0;
        se.is_active         = true;
        se.apy               = apy;
        se.stake_id          = ctx.accounts.user_account.stake_count;
        se.bump              = ctx.bumps.stake_entry;

        ctx.accounts.user_account.total_staked =
            ctx.accounts.user_account.total_staked.checked_add(staked_amount).unwrap();
        // Update this user's team_total_staked (will also be updated by admin crank for ancestors)
        ctx.accounts.user_account.team_total_staked =
            ctx.accounts.user_account.team_total_staked.checked_add(staked_amount).unwrap();
        ctx.accounts.platform.total_staked =
            ctx.accounts.platform.total_staked.checked_add(staked_amount).unwrap();
        // This entry is credited upline below (v5), so it must never count as legacy.
        mark_v5_active(&mut ctx.accounts.platform, now);
        ctx.accounts.user_account.stake_count =
            ctx.accounts.user_account.stake_count.checked_add(1).unwrap();

        // ── Upline: team_total_staked credit (always) + 10-level referral rewards ──
        // remaining_accounts layout: pairs of [UserAccount PDA (mut), reward ATA (mut)]
        // pair index 0 = Level 1 (direct referrer), index 1 = Level 2, …, index 9 = Level 10.
        // The upline is MANDATORY and verified against the on-chain referrer chain
        // (see verified_upline) — a stake that omits or substitutes an ancestor is
        // rejected, so every upline's Team Target progress is always credited.
        let upline = verified_upline(
            ctx.remaining_accounts, 2,
            ctx.accounts.user_account.referrer, ctx.accounts.owner.key(), ctx.program_id,
        )?;
        if !upline.is_empty() {
            let remaining           = ctx.remaining_accounts;
            let bump                = ctx.accounts.platform.bump;
            let seeds               = &[b"platform".as_ref(), &[bump]];
            let signer              = &[&seeds[..]];
            let reward_vault_ai     = ctx.accounts.reward_vault.to_account_info();
            let token_program_ai    = ctx.accounts.token_program.to_account_info();
            let platform_ai         = ctx.accounts.platform.to_account_info();
            // Pre-read reward mint for ATA verification (C1)
            let reward_mint_key     = ctx.accounts.reward_vault.mint;

            for (level, &(pair_start, expected_key)) in upline.iter().enumerate() {
                let ref_user_ai   = &remaining[pair_start];
                let ref_reward_ai = &remaining[pair_start + 1];

                // Identity + chain order already verified by verified_upline. One decode
                // per ancestor (read + update + write in a single borrow — see below).
                let mut data = ref_user_ai.try_borrow_mut_data()
                    .map_err(|_| error!(StakingError::Unauthorized))?;
                let mut updated = {
                    let mut slice: &[u8] = &data[8..];
                    UserAccount::deserialize(&mut slice)
                        .map_err(|_| error!(StakingError::Unauthorized))?
                };
                let is_blocked = updated.is_blocked;

                // Use stored per-level %; fall back to compile-time constant for legacy accounts (field = 0).
                let level_bps  = if ctx.accounts.platform.referral_percentages[level] > 0 {
                    ctx.accounts.platform.referral_percentages[level]
                } else {
                    REFERRAL_PERCENTAGES[level]
                };
                let ref_reward = staked_amount.checked_mul(level_bps).unwrap().checked_div(10_000).unwrap();
                // ref_rate == 0 turns off stake-time referral PAYMENTS only — the
                // team_total_staked/team_size credit below always applies.
                let can_pay    = ref_rate > 0 && !is_blocked && ref_reward > 0 && ctx.accounts.platform.reward_pool_balance >= ref_reward;

                // [C1] Verify reward ATA — soft-checked, mirrors claim_rewards/compound_rewards'
                // ata_ok pattern below. A malformed/missing/mismatched ATA (e.g. the referrer
                // staked their full balance and their wallet auto-closed the resulting empty
                // ATA to reclaim rent) now skips just this level's payment instead of hard-
                // failing the staker's entire transaction with InvalidReferralATA — that bug
                // blocked every downstream stake whenever any single upline referrer's ATA was
                // temporarily gone, even though team_total_staked/team_size below don't depend
                // on payment at all and always should have gone through regardless.
                let ata_ok = can_pay && is_reward_ata_of(ref_reward_ai, &reward_mint_key, &expected_key);
                let will_pay = can_pay && ata_ok;

                // Mutable update: team_total_staked (always) + total_referral_rewards (if paying)
                // Single write per ancestor — automatic team tracking.
                updated.team_total_staked = updated.team_total_staked.saturating_add(staked_amount);
                // On first stake: stake_count was already incremented to 1 before this loop,
                // so stake_count == 1 means this is the user's very first stake.
                if level == 0 && ctx.accounts.user_account.stake_count == 1 {
                    updated.referral_count = updated.referral_count.saturating_add(1);
                    updated.team_size      = updated.team_size.saturating_add(1);
                }
                if will_pay {
                    updated.total_referral_rewards = updated.total_referral_rewards
                        .checked_add(ref_reward).unwrap();
                }
                updated.serialize(&mut &mut data[8..])
                    .map_err(|_| error!(StakingError::Unauthorized))?;
                drop(data); // release the borrow before the token CPI below

                if !will_pay { continue; }

                // Transfer reward_vault → referrer's reward ATA
                token::transfer(CpiContext::new_with_signer(
                    token_program_ai.clone(),
                    Transfer {
                        from:      reward_vault_ai.clone(),
                        to:        ref_reward_ai.clone(),
                        authority: platform_ai.clone(),
                    },
                    signer,
                ), ref_reward)?;

                ctx.accounts.platform.reward_pool_balance =
                    ctx.accounts.platform.reward_pool_balance.checked_sub(ref_reward).unwrap();

                emit!(ReferralReward {
                    staker:   ctx.accounts.owner.key(),
                    referrer: expected_key,
                    amount:   ref_reward,
                    level:    level as u8,
                });
            }
        }
        emit!(TokensStaked { user: ctx.accounts.owner.key(), amount: staked_amount, fee, lock_period: lock_days, unlock_at, apy });
        Ok(())
    }

    pub fn claim_rewards<'info>(ctx: Context<'_, '_, '_, 'info, ClaimRewards<'info>>, _stake_entry_id: u64) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(!ctx.accounts.user_account.is_blocked, StakingError::UserBlocked);
        require!(ctx.accounts.stake_entry.is_active, StakingError::StakeNotActive);

        let now     = Clock::get()?.unix_timestamp;
        let elapsed = now - ctx.accounts.stake_entry.last_claim_at;
        require!(elapsed >= CLAIM_INTERVAL, StakingError::ClaimTooEarly);

        let intervals    = elapsed as u64 / CLAIM_INTERVAL as u64;
        // Always use live PoS APY — dynamic, changes with total_staked in real time.
        let effective_apy = get_effective_apy_bps(
            &ctx.accounts.platform,
            ctx.accounts.platform.base_apy[ctx.accounts.stake_entry.lock_period_index as usize],
        );
        // Use u128 to avoid overflow: amount (≤5e14) * apy (≤30000) * intervals can exceed u64::MAX.
        let gross_reward: u64 = {
            let r = (ctx.accounts.stake_entry.amount as u128)
                .checked_mul(effective_apy as u128).unwrap()
                .checked_mul(intervals as u128).unwrap()
                .checked_div(1460u128 * 10_000).unwrap();
            r.min(u64::MAX as u128) as u64
        };

        require!(gross_reward > 0, StakingError::NoRewardsToClaim);

        // Team Target is no longer an APY boost on claims — it is paid once per tier,
        // directly in FBiT, by claim_team_target_reward.
        let total_gross = gross_reward;

        // Platform fee (0.01%) — applies always, whether renounced or not. Routes to
        // admin_reward_account, which resolves to the authority's ATA normally or
        // the fee_recipient's ATA after renouncement (see ClaimRewards account constraints).
        let fee         = total_gross.checked_mul(PLATFORM_FEE_BPS).unwrap().checked_div(10_000).unwrap();
        let after_fee   = total_gross.checked_sub(fee).unwrap();

        // Live burn_bps is force-kept at CLAIM_BURN_BPS (5%) here — set_burn_bps is
        // permanently disabled post-renouncement, so this self-corrects the stored
        // field on every claim instead of letting it drift stale (see the v2.1
        // "displayed vs. actual burn rate" incident in the Changelog).
        if ctx.accounts.platform.burn_bps != CLAIM_BURN_BPS {
            ctx.accounts.platform.burn_bps = CLAIM_BURN_BPS;
        }
        let base_burn = after_fee.checked_mul(CLAIM_BURN_BPS).unwrap().checked_div(10_000).unwrap();

        let total_required = total_gross;
        require!(ctx.accounts.platform.reward_pool_balance >= total_required, StakingError::InsufficientRewardPool);

        let bump    = ctx.accounts.platform.bump;
        let seeds   = &[b"platform".as_ref(), &[bump]];
        let signer  = &[&seeds[..]];
        let tp      = ctx.accounts.token_program.to_account_info();
        let vault   = ctx.accounts.reward_vault.to_account_info();
        let plat_ai = ctx.accounts.platform.to_account_info();

        if fee > 0 {
            token::transfer(CpiContext::new_with_signer(tp.clone(), Transfer {
                from: vault.clone(), to: ctx.accounts.admin_reward_account.to_account_info(), authority: plat_ai.clone(),
            }, signer), fee)?;
            if ctx.accounts.platform.is_renounced {
                ctx.accounts.platform.total_fees_collected =
                    ctx.accounts.platform.total_fees_collected.checked_add(fee).unwrap();
                emit!(RenounceFeeCollected {
                    recipient:            ctx.accounts.platform.fee_recipient,
                    claimant:             ctx.accounts.owner.key(),
                    fee_amount:           fee,
                    total_fees_collected: ctx.accounts.platform.total_fees_collected,
                });
            }
        }

        // ── Claim-time recurring referral (levels 1-5, see CLAIM_REFERRAL_BPS) ──
        // Separate from the one-time stake-time referral (REFERRAL_PERCENTAGES) —
        // paid entirely out of THIS claim's own after-fee amount, never drawn from
        // the pool beyond what this claim already costs it (total_required above is
        // unchanged by this). remaining_accounts layout: pairs of
        // [UserAccount PDA (mut), reward ATA (mut)], pair 0 = level 1 (direct referrer).
        let mut referral_paid_amount: u64 = 0;
        let mut referral_paid_bps: u64 = 0;
        {
            let remaining        = ctx.remaining_accounts;
            let mut cur_referrer = ctx.accounts.user_account.referrer;
            let reward_mint_key  = ctx.accounts.reward_vault.mint;

            for level in 0..CLAIM_REFERRAL_LEVELS {
                let pair_start = level * 2;
                if pair_start + 1 >= remaining.len() { break; }
                let Some(expected_key) = cur_referrer else { break; };
                if expected_key == ctx.accounts.owner.key() { break; }

                let ref_user_ai   = &remaining[pair_start];
                let ref_reward_ai = &remaining[pair_start + 1];

                if ref_user_ai.owner != ctx.program_id { break; }

                let (user_owner, is_blocked, referrer_staked, next_ref): (Pubkey, bool, u64, Option<Pubkey>) = {
                    let data = ref_user_ai.try_borrow_data()
                        .map_err(|_| error!(StakingError::Unauthorized))?;
                    let mut slice: &[u8] = &data[8..];
                    match UserAccount::deserialize(&mut slice) {
                        Ok(u) => (u.owner, u.is_blocked, u.total_staked, u.referrer),
                        Err(_) => break,
                    }
                };

                // Verify identity BEFORE advancing the chain — same reasoning as stake()'s
                // referral walk: continuing with an unverified account would let an
                // attacker inject a fake ancestor. Once verified, advance regardless of
                // whether this level ends up actually payable (blocked/inactive/bad ATA
                // below don't invalidate the verified chain for deeper levels).
                if user_owner != expected_key { break; }
                cur_referrer = next_ref;

                let level_bps    = CLAIM_REFERRAL_BPS[level];
                let level_amount = after_fee.checked_mul(level_bps).unwrap().checked_div(10_000).unwrap();
                // "Active" mirrors the stake-time referral rule (register_user):
                // a referrer must already have staked to keep earning here too.
                let can_pay = !is_blocked && referrer_staked > 0 && level_amount > 0;
                if !can_pay { continue; }

                if ref_reward_ai.owner != &token::ID { continue; }
                let ata_ok = {
                    let ata_data = match ref_reward_ai.try_borrow_data() { Ok(d) => d, Err(_) => continue };
                    if ata_data.len() < 64 { false } else {
                        let ata_mint: [u8; 32]  = ata_data[0..32].try_into().unwrap();
                        let ata_owner: [u8; 32] = ata_data[32..64].try_into().unwrap();
                        Pubkey::from(ata_mint) == reward_mint_key && Pubkey::from(ata_owner) == expected_key
                    }
                };
                if !ata_ok { continue; } // malformed/mismatched ATA — this level's share stays unpaid, not an error

                token::transfer(CpiContext::new_with_signer(
                    tp.clone(),
                    Transfer { from: vault.clone(), to: ref_reward_ai.clone(), authority: plat_ai.clone() },
                    signer,
                ), level_amount)?;

                {
                    let mut data = ref_user_ai.try_borrow_mut_data()
                        .map_err(|_| error!(StakingError::Unauthorized))?;
                    let mut updated = {
                        let mut slice: &[u8] = &data[8..];
                        UserAccount::deserialize(&mut slice).map_err(|_| error!(StakingError::Unauthorized))?
                    };
                    updated.total_referral_rewards = updated.total_referral_rewards.checked_add(level_amount).unwrap();
                    updated.serialize(&mut &mut data[8..]).map_err(|_| error!(StakingError::Unauthorized))?;
                }

                referral_paid_amount = referral_paid_amount.checked_add(level_amount).unwrap();
                referral_paid_bps    = referral_paid_bps.checked_add(level_bps).unwrap();
                emit!(ClaimReferralPaid { claimant: ctx.accounts.owner.key(), referrer: expected_key, level: level as u8, amount: level_amount });
            }
        }

        // Any level that wasn't paid (chain too short, blocked/inactive referrer, no
        // referrer at all, or a malformed ATA) has its share split 50/50 between extra
        // burn and the claiming user — it never silently reverts to the user in full,
        // and it never inflates what the reward pool has to fund.
        let unpaid_bps    = CLAIM_REFERRAL_TOTAL_BPS.checked_sub(referral_paid_bps).unwrap();
        let unpaid_amount = after_fee.checked_mul(unpaid_bps).unwrap().checked_div(10_000).unwrap();
        let burn_extra    = unpaid_amount.checked_div(2).unwrap();
        let burn_amount   = base_burn.checked_add(burn_extra).unwrap();
        let user_reward   = after_fee
            .checked_sub(burn_amount).unwrap()
            .checked_sub(referral_paid_amount).unwrap();

        token::transfer(CpiContext::new_with_signer(tp.clone(), Transfer {
            from: vault.clone(), to: ctx.accounts.user_token_account.to_account_info(), authority: plat_ai.clone(),
        }, signer), user_reward)?;

        // Burn 1:1 equivalent from the reward vault
        token::burn(CpiContext::new_with_signer(tp, Burn {
            mint:      ctx.accounts.reward_token_mint.to_account_info(),
            from:      vault,
            authority: plat_ai,
        }, signer), burn_amount)?;

        ctx.accounts.stake_entry.last_claim_at = now;
        ctx.accounts.stake_entry.total_claimed =
            ctx.accounts.stake_entry.total_claimed.checked_add(user_reward).unwrap();
        ctx.accounts.user_account.total_rewards_earned =
            ctx.accounts.user_account.total_rewards_earned.checked_add(user_reward).unwrap();
        ctx.accounts.platform.reward_pool_balance =
            ctx.accounts.platform.reward_pool_balance.checked_sub(total_required).unwrap();
        ctx.accounts.platform.total_burned =
            ctx.accounts.platform.total_burned.checked_add(burn_amount).unwrap();

        emit!(TokensBurned { user: ctx.accounts.owner.key(), burn_amount, total_burned: ctx.accounts.platform.total_burned });
        emit!(RewardsClaimed { user: ctx.accounts.owner.key(), amount: user_reward, fee, timestamp: now });
        Ok(())
    }

    pub fn compound_rewards<'info>(ctx: Context<'_, '_, '_, 'info, CompoundRewards<'info>>) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(!ctx.accounts.user_account.is_blocked, StakingError::UserBlocked);
        require!(ctx.accounts.stake_entry.is_active, StakingError::StakeNotActive);

        let now     = Clock::get()?.unix_timestamp;
        let elapsed = now - ctx.accounts.stake_entry.last_claim_at;
        require!(elapsed >= CLAIM_INTERVAL, StakingError::ClaimTooEarly);

        let intervals    = elapsed as u64 / CLAIM_INTERVAL as u64;
        // Always use live PoS APY — dynamic, changes with total_staked in real time.
        let effective_apy = get_effective_apy_bps(
            &ctx.accounts.platform,
            ctx.accounts.platform.base_apy[ctx.accounts.stake_entry.lock_period_index as usize],
        );
        // Use u128 to avoid overflow: amount (≤5e14) * apy (≤30000) * intervals can exceed u64::MAX.
        let gross_reward: u64 = {
            let r = (ctx.accounts.stake_entry.amount as u128)
                .checked_mul(effective_apy as u128).unwrap()
                .checked_mul(intervals as u128).unwrap()
                .checked_div(1460u128 * 10_000).unwrap();
            r.min(u64::MAX as u128) as u64
        };

        require!(gross_reward > 0, StakingError::NoRewardsToClaim);

        // No Team Target APY boost — see claim_rewards / claim_team_target_reward.
        let total_gross = gross_reward;

        // Platform fee (0.01%) — applies always, whether renounced or not. Routes to
        // admin_reward_account, which resolves to the authority's ATA normally or
        // the fee_recipient's ATA after renouncement (see CompoundRewards account constraints).
        let fee             = total_gross.checked_mul(PLATFORM_FEE_BPS).unwrap().checked_div(10_000).unwrap();
        let after_fee       = total_gross.checked_sub(fee).unwrap();

        // Live burn_bps is force-kept at CLAIM_BURN_BPS (5%) — see claim_rewards for why.
        if ctx.accounts.platform.burn_bps != CLAIM_BURN_BPS {
            ctx.accounts.platform.burn_bps = CLAIM_BURN_BPS;
        }
        let base_burn = after_fee.checked_mul(CLAIM_BURN_BPS).unwrap().checked_div(10_000).unwrap();

        let total_required = total_gross;
        require!(
            ctx.accounts.platform.reward_pool_balance >= total_required,
            StakingError::InsufficientRewardPool
        );

        let bump    = ctx.accounts.platform.bump;
        let seeds   = &[b"platform".as_ref(), &[bump]];
        let signer  = &[&seeds[..]];
        let tp      = ctx.accounts.token_program.to_account_info();
        let vault   = ctx.accounts.reward_vault.to_account_info();
        let plat_ai = ctx.accounts.platform.to_account_info();

        if fee > 0 {
            token::transfer(CpiContext::new_with_signer(tp.clone(), Transfer {
                from: vault.clone(), to: ctx.accounts.admin_reward_account.to_account_info(), authority: plat_ai.clone(),
            }, signer), fee)?;
            if ctx.accounts.platform.is_renounced {
                ctx.accounts.platform.total_fees_collected =
                    ctx.accounts.platform.total_fees_collected.checked_add(fee).unwrap();
                emit!(RenounceFeeCollected {
                    recipient:            ctx.accounts.platform.fee_recipient,
                    claimant:             ctx.accounts.owner.key(),
                    fee_amount:           fee,
                    total_fees_collected: ctx.accounts.platform.total_fees_collected,
                });
            }
        }

        // ── Upline (MANDATORY, up to 10 levels, verified — see verified_upline) ──
        // remaining_accounts layout: pairs of [UserAccount PDA (mut), reward ATA (mut)],
        // pair 0 = level 1. Levels 1-5 receive the claim-time recurring referral;
        // ALL levels (1-10) get this compound's amount credited to team_total_staked,
        // mirroring stake() — so a later unstake() decrement of the full stake amount
        // (compounded part included) matches what the upline was actually credited.
        let upline = verified_upline(
            ctx.remaining_accounts, 2,
            ctx.accounts.user_account.referrer, ctx.accounts.owner.key(), ctx.program_id,
        )?;

        // ── Claim-time recurring referral (levels 1-5) — see claim_rewards for the
        // full explanation; identical payout logic.
        let mut referral_paid_amount: u64 = 0;
        let mut referral_paid_bps: u64 = 0;
        {
            let remaining        = ctx.remaining_accounts;
            let reward_mint_key  = ctx.accounts.reward_vault.mint;

            for (level, &(pair_start, expected_key)) in upline.iter().enumerate().take(CLAIM_REFERRAL_LEVELS) {
                let ref_user_ai   = &remaining[pair_start];
                let ref_reward_ai = &remaining[pair_start + 1];

                let (is_blocked, referrer_staked): (bool, u64) = {
                    let data = ref_user_ai.try_borrow_data()
                        .map_err(|_| error!(StakingError::Unauthorized))?;
                    let mut slice: &[u8] = &data[8..];
                    let u = UserAccount::deserialize(&mut slice)
                        .map_err(|_| error!(StakingError::Unauthorized))?;
                    (u.is_blocked, u.total_staked)
                };

                let level_bps    = CLAIM_REFERRAL_BPS[level];
                let level_amount = after_fee.checked_mul(level_bps).unwrap().checked_div(10_000).unwrap();
                let can_pay = !is_blocked && referrer_staked > 0 && level_amount > 0;
                if !can_pay { continue; }

                if !is_reward_ata_of(ref_reward_ai, &reward_mint_key, &expected_key) { continue; }

                token::transfer(CpiContext::new_with_signer(
                    tp.clone(),
                    Transfer { from: vault.clone(), to: ref_reward_ai.clone(), authority: plat_ai.clone() },
                    signer,
                ), level_amount)?;

                {
                    let mut data = ref_user_ai.try_borrow_mut_data()
                        .map_err(|_| error!(StakingError::Unauthorized))?;
                    let mut updated = {
                        let mut slice: &[u8] = &data[8..];
                        UserAccount::deserialize(&mut slice).map_err(|_| error!(StakingError::Unauthorized))?
                    };
                    updated.total_referral_rewards = updated.total_referral_rewards.checked_add(level_amount).unwrap();
                    updated.serialize(&mut &mut data[8..]).map_err(|_| error!(StakingError::Unauthorized))?;
                }

                referral_paid_amount = referral_paid_amount.checked_add(level_amount).unwrap();
                referral_paid_bps    = referral_paid_bps.checked_add(level_bps).unwrap();
                emit!(ClaimReferralPaid { claimant: ctx.accounts.owner.key(), referrer: expected_key, level: level as u8, amount: level_amount });
            }
        }

        let unpaid_bps       = CLAIM_REFERRAL_TOTAL_BPS.checked_sub(referral_paid_bps).unwrap();
        let unpaid_amount    = after_fee.checked_mul(unpaid_bps).unwrap().checked_div(10_000).unwrap();
        let burn_extra       = unpaid_amount.checked_div(2).unwrap();
        let burn_amount      = base_burn.checked_add(burn_extra).unwrap();
        let compound_amount  = after_fee
            .checked_sub(burn_amount).unwrap()
            .checked_sub(referral_paid_amount).unwrap();

        // Burn 1:1 equivalent from the reward vault
        token::burn(CpiContext::new_with_signer(tp, Burn {
            mint:      ctx.accounts.reward_token_mint.to_account_info(),
            from:      vault,
            authority: plat_ai,
        }, signer), burn_amount)?;

        ctx.accounts.platform.reward_pool_balance =
            ctx.accounts.platform.reward_pool_balance.checked_sub(total_required).unwrap();
        ctx.accounts.platform.total_burned =
            ctx.accounts.platform.total_burned.checked_add(burn_amount).unwrap();
        ctx.accounts.platform.total_staked =
            ctx.accounts.platform.total_staked.checked_add(compound_amount).unwrap();

        ctx.accounts.stake_entry.amount =
            ctx.accounts.stake_entry.amount.checked_add(compound_amount).unwrap();
        ctx.accounts.stake_entry.last_claim_at = now;

        ctx.accounts.user_account.total_staked =
            ctx.accounts.user_account.total_staked.checked_add(compound_amount).unwrap();
        ctx.accounts.user_account.team_total_staked =
            ctx.accounts.user_account.team_total_staked.checked_add(compound_amount).unwrap();
        ctx.accounts.user_account.total_rewards_earned =
            ctx.accounts.user_account.total_rewards_earned.checked_add(compound_amount).unwrap();

        // Credit the compounded amount to every verified ancestor (levels 1-10) —
        // it is now part of this stake, exactly like a fresh stake() would credit it.
        // Legacy (pre-v5) entries are left out on both sides: unstake doesn't debit
        // them either (see unstake), so their upline credit stays as it was.
        mark_v5_active(&mut ctx.accounts.platform, now);
        let is_legacy = ctx.accounts.stake_entry.staked_at < ctx.accounts.platform.v5_activated_at;
        if compound_amount > 0 && !is_legacy {
            for &(idx, _) in upline.iter() {
                adjust_team_total_staked(&ctx.remaining_accounts[idx], compound_amount, false)?;
            }
        }

        emit!(TokensBurned { user: ctx.accounts.owner.key(), burn_amount, total_burned: ctx.accounts.platform.total_burned });
        emit!(RewardsCompounded {
            user: ctx.accounts.owner.key(), amount: compound_amount, fee,
            new_stake: ctx.accounts.stake_entry.amount, timestamp: now,
        });
        Ok(())
    }

    pub fn unstake<'info>(ctx: Context<'_, '_, '_, 'info, Unstake<'info>>) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(ctx.accounts.stake_entry.is_active, StakingError::StakeNotActive);
        let now = Clock::get()?.unix_timestamp;
        require!(now >= ctx.accounts.stake_entry.unlock_at, StakingError::LockPeriodActive);

        let amount      = ctx.accounts.stake_entry.amount;
        // Platform fee (0.01%) — applies always, whether renounced or not. Routes to
        // admin_stake_account, which resolves to the authority's ATA normally or
        // the fee_recipient's ATA after renouncement (see Unstake account constraints).
        let fee         = amount.checked_mul(PLATFORM_FEE_BPS).unwrap().checked_div(10_000).unwrap();
        let user_amount = amount.checked_sub(fee).unwrap();

        let bump    = ctx.accounts.platform.bump;
        let seeds   = &[b"platform".as_ref(), &[bump]];
        let signer  = &[&seeds[..]];
        let tp      = ctx.accounts.token_program.to_account_info();
        let vault   = ctx.accounts.stake_vault.to_account_info();
        let plat_ai = ctx.accounts.platform.to_account_info();

        if fee > 0 {
            token::transfer(CpiContext::new_with_signer(tp.clone(), Transfer {
                from: vault.clone(), to: ctx.accounts.admin_stake_account.to_account_info(), authority: plat_ai.clone(),
            }, signer), fee)?;
            if ctx.accounts.platform.is_renounced {
                ctx.accounts.platform.total_fees_collected =
                    ctx.accounts.platform.total_fees_collected.checked_add(fee).unwrap();
            }
        }
        token::transfer(CpiContext::new_with_signer(tp, Transfer {
            from: vault, to: ctx.accounts.user_token_account.to_account_info(), authority: plat_ai,
        }, signer), user_amount)?;

        ctx.accounts.stake_entry.is_active = false;
        ctx.accounts.user_account.total_staked =
            ctx.accounts.user_account.total_staked.checked_sub(amount).unwrap();
        // Reduce own team_total_staked
        ctx.accounts.user_account.team_total_staked =
            ctx.accounts.user_account.team_total_staked.saturating_sub(amount);
        ctx.accounts.platform.total_staked =
            ctx.accounts.platform.total_staked.checked_sub(amount).unwrap();

        // ── Decrement ancestors' team_total_staked to mirror stake()'s unconditional
        // credit (see the referral loop in stake()) — otherwise a downline's
        // team_total_staked contribution would stay credited to every upline forever,
        // even after the downline fully unstakes. remaining_accounts layout: one
        // UserAccount PDA per level (no reward ATA needed — nothing is transferred
        // here, only a counter is corrected). Identity is verified against the live
        // on-chain `.referrer` chain exactly like stake()'s walk, so a caller cannot
        // target an arbitrary account — only their own true upline chain is touched.
        // MANDATORY (v5): the full verified upline must be supplied (see
        // verified_upline) — an unstake that omits it is rejected, so nobody can keep
        // a withdrawn stake credited to an upline's Team Target progress.
        //
        // LEGACY entries (staked before v5 went live) are skipped entirely: pre-v5
        // compounds grew their `amount` without ever crediting the upline, so
        // debiting the full amount would wipe out OTHER members' genuine
        // contributions from honest ancestors' counters. Skipping is the safe side
        // for users; any leftover credit is bounded by the Team Target safety
        // limits (own-stake requirement + 30-day pool budget). It also means a
        // legacy unstake never depends on the upline accounts at all.
        mark_v5_active(&mut ctx.accounts.platform, now);
        let is_legacy = ctx.accounts.stake_entry.staked_at < ctx.accounts.platform.v5_activated_at;
        if !is_legacy {
            let upline = verified_upline(
                ctx.remaining_accounts, 1,
                ctx.accounts.user_account.referrer, ctx.accounts.owner.key(), ctx.program_id,
            )?;
            for &(idx, _) in upline.iter() {
                adjust_team_total_staked(&ctx.remaining_accounts[idx], amount, true)?;
            }
        }

        emit!(TokensUnstaked { user: ctx.accounts.owner.key(), amount: user_amount, fee, timestamp: now });
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // TEAM TARGET REWARD  (one-time direct FBiT per tier — replaces the old APY boost)
    // ─────────────────────────────────────────────────────────────────────────────

    /// Claims the Team Target Reward for `tier_index` (0-9), once per wallet per
    /// tier, directly in FBiT from the reward pool:
    /// team_tier_min_staked × team_tier_bonus_bps / 10_000 (Tier 1 = 100,000 × 1% = 1,000).
    /// Requirements, checked here:
    ///   • the caller's DOWNLINE stake (own stake excluded) ≥ the tier threshold,
    ///   • the caller has an active stake of their own (any amount — v5.2 removed
    ///     the "own stake ≥ reward" rule),
    ///   • not blocked / not paused,
    ///   • never claimed before by this wallet — the `team_reward_claim` PDA
    ///     (seeds: "team_reward", owner, tier) is `init`, so a double claim fails.
    /// The record locks in the full entitlement. What the 30-day pool budget
    /// allows is paid now (possibly all of it, possibly 0); the rest is collected
    /// later with claim_team_target_remainder. No fee / burn / referral split.
    pub fn claim_team_target_reward(ctx: Context<ClaimTeamTargetReward>, tier_index: u8) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(!ctx.accounts.user_account.is_blocked, StakingError::UserBlocked);
        require!((tier_index as usize) < ctx.accounts.platform.team_tier_min_staked.len(), StakingError::InvalidTierIndex);
        require!(ctx.accounts.user_account.total_staked > 0, StakingError::NoActiveStake);
        // Thresholds/bonus must be the v5.2 table before they are read.
        apply_team_tier_table(&mut ctx.accounts.platform);

        let tier      = tier_index as usize;
        let min_team  = ctx.accounts.platform.team_tier_min_staked[tier];
        require!(min_team > 0, StakingError::InvalidTierIndex);
        let downline  = downline_staked(&ctx.accounts.user_account);
        require!(downline >= min_team, StakingError::TeamTargetNotReached);

        let reward = team_target_reward_amount(&ctx.accounts.platform, tier);
        require!(reward > 0, StakingError::NoRewardsToClaim);

        let now = Clock::get()?.unix_timestamp;
        mark_v5_active(&mut ctx.accounts.platform, now);
        let pay = take_team_reward_budget(&mut ctx.accounts.platform, reward, now);
        if pay > 0 {
            let bump   = ctx.accounts.platform.bump;
            let seeds  = &[b"platform".as_ref(), &[bump]];
            let signer = &[&seeds[..]];
            token::transfer(CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from:      ctx.accounts.reward_vault.to_account_info(),
                    to:        ctx.accounts.user_token_account.to_account_info(),
                    authority: ctx.accounts.platform.to_account_info(),
                },
                signer,
            ), pay)?;
        }

        let rec = &mut ctx.accounts.team_reward_claim;
        rec.owner        = ctx.accounts.owner.key();
        rec.tier_index   = tier_index;
        rec.amount       = reward;
        rec.paid         = pay;
        rec.claimed_at   = now;
        rec.last_paid_at = if pay > 0 { now } else { 0 };
        rec.bump         = ctx.bumps.team_reward_claim;

        emit!(TeamTargetRewardClaimed {
            user: ctx.accounts.owner.key(),
            tier_index,
            min_team_staked: min_team,
            downline_staked: downline,
            amount: reward,
            paid: pay,
            timestamp: now,
        });
        Ok(())
    }

    /// Pays (part of) what is still owed on an already-claimed tier, as far as the
    /// current 30-day pool budget allows. No own-stake requirement (v5.2).
    /// The downline is NOT re-checked: the target was verified when the entitlement
    /// was locked in.
    pub fn claim_team_target_remainder(ctx: Context<ClaimTeamTargetRemainder>, tier_index: u8) -> Result<()> {
        require!(!ctx.accounts.platform.is_paused, StakingError::PlatformPaused);
        require!(!ctx.accounts.user_account.is_blocked, StakingError::UserBlocked);
        let owed = ctx.accounts.team_reward_claim.amount.saturating_sub(ctx.accounts.team_reward_claim.paid);
        require!(owed > 0, StakingError::TeamRewardFullyPaid);

        let now = Clock::get()?.unix_timestamp;
        mark_v5_active(&mut ctx.accounts.platform, now);
        let pay = take_team_reward_budget(&mut ctx.accounts.platform, owed, now);
        require!(pay > 0, StakingError::TeamRewardBudgetExhausted);

        let bump   = ctx.accounts.platform.bump;
        let seeds  = &[b"platform".as_ref(), &[bump]];
        let signer = &[&seeds[..]];
        token::transfer(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            Transfer {
                from:      ctx.accounts.reward_vault.to_account_info(),
                to:        ctx.accounts.user_token_account.to_account_info(),
                authority: ctx.accounts.platform.to_account_info(),
            },
            signer,
        ), pay)?;

        let rec = &mut ctx.accounts.team_reward_claim;
        rec.paid         = rec.paid.saturating_add(pay);
        rec.last_paid_at = now;

        emit!(TeamTargetRemainderPaid {
            user: ctx.accounts.owner.key(),
            tier_index,
            paid: pay,
            remaining: rec.amount.saturating_sub(rec.paid),
            timestamp: now,
        });
        Ok(())
    }

    /// Permissionless: writes the fixed v5.2 Team Target tier table into the
    /// Platform account (no arguments, so it can only ever set those constants).
    /// Any stake / compound / unstake / claim does the same; this just lets the
    /// new table show on the website right after the upgrade.
    pub fn sync_team_tiers(ctx: Context<SyncTeamTiers>) -> Result<()> {
        apply_team_tier_table(&mut ctx.accounts.platform);
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // ADMIN
    // ─────────────────────────────────────────────────────────────────────────────

    pub fn set_annual_emission(ctx: Context<AdminAction>, annual_emission: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(annual_emission > 0, StakingError::InvalidAmount);
        ctx.accounts.platform.annual_emission = annual_emission;
        emit!(AnnualEmissionUpdated { annual_emission });
        Ok(())
    }

    pub fn set_burn_bps(ctx: Context<AdminAction>, burn_bps: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(burn_bps <= 5000, StakingError::BurnBpsTooHigh);
        ctx.accounts.platform.burn_bps = burn_bps;
        emit!(BurnBpsUpdated { burn_bps });
        Ok(())
    }

    /// Admin: update per-level referral percentages (in BPS).
    /// Total across all 10 levels must not exceed MAX_TOTAL_REFERRAL_BPS (50%).
    pub fn set_referral_percentages(ctx: Context<AdminAction>, percentages: [u64; 10]) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        let total: u64 = percentages.iter().sum();
        require!(total <= MAX_TOTAL_REFERRAL_BPS, StakingError::ReferralPercentagesTooHigh);
        ctx.accounts.platform.referral_percentages = percentages;
        emit!(ReferralPercentagesUpdated { percentages });
        Ok(())
    }

    pub fn set_referral_reward_rate(ctx: Context<AdminAction>, new_rate: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.platform.referral_reward_rate = new_rate;
        emit!(ReferralRateUpdated { new_rate });
        Ok(())
    }

    /// Admin: point the platform at a different stake/reward token mint.
    /// Existing vaults stay bound to their original mint (SPL token accounts can't be
    /// re-pointed) — callers must supply freshly created vaults for the new mint via
    /// the accounts passed into stake/claim/etc. after this call.
    pub fn set_token_mints(ctx: Context<AdminAction>, new_stake_mint: Pubkey, new_reward_mint: Pubkey) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.platform.stake_token_mint  = new_stake_mint;
        ctx.accounts.platform.reward_token_mint = new_reward_mint;
        emit!(TokenMintsUpdated { stake_token_mint: new_stake_mint, reward_token_mint: new_reward_mint });
        Ok(())
    }

    /// Admin-only, one-time-use after `set_token_mints`: zero out the accumulated
    /// financial counters that were denominated in the OLD mint's tokens/decimals.
    /// `set_token_mints` only repoints the mint pubkeys — it does not (and must
    /// not) move any tokens, so these counters are left stale, no longer matching
    /// the real balance of the freshly created (empty) vaults for the new mint.
    /// Left in place, they would corrupt `release_emission`/`claim_rewards` math
    /// (e.g. treating an empty new reserve vault as if it still held the old
    /// reserve balance). Does NOT touch identity/config fields (authority, mints,
    /// rates, team tiers, referral percentages, total_users, is_renounced) —
    /// only resets accumulated stats that are meaningless across a mint change.
    pub fn reset_platform_stats(ctx: Context<AdminAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        let p = &mut ctx.accounts.platform;
        p.total_staked             = 0;
        p.reward_pool_balance      = 0;
        p.total_burned             = 0;
        p.total_reserve            = 0;
        p.total_emission_released  = 0;
        p.emission_start_time      = 0;
        p.last_release_time        = 0;
        emit!(PlatformStatsReset { authority: ctx.accounts.authority.key() });
        Ok(())
    }

    /// Admin-only cleanup: burns the ENTIRE balance of a stale token vault still owned
    /// by the Platform PDA — e.g. the old reserve/stake/reward vault left behind by a
    /// token migration (`set_token_mints`), which repoints the platform's mint pubkeys
    /// but never moves the old vaults' balances. Hard-blocked by the account constraints
    /// from ever touching a vault denominated in the CURRENT stake/reward mint — this can
    /// only destroy tokens that are already orphaned relative to the live platform config,
    /// never live user/reserve funds. Closes the vault afterward, returning its
    /// rent-exempt SOL to the admin.
    pub fn burn_stale_vault(ctx: Context<BurnStaleVault>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        let amount = ctx.accounts.stale_vault.amount;
        require!(amount > 0, StakingError::InvalidAmount);

        let bump   = ctx.accounts.platform.bump;
        let seeds  = &[b"platform".as_ref(), &[bump]];
        let signer = &[&seeds[..]];

        token::burn(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            Burn {
                mint:      ctx.accounts.stale_mint.to_account_info(),
                from:      ctx.accounts.stale_vault.to_account_info(),
                authority: ctx.accounts.platform.to_account_info(),
            },
            signer,
        ), amount)?;

        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account:     ctx.accounts.stale_vault.to_account_info(),
                destination: ctx.accounts.authority.to_account_info(),
                authority:   ctx.accounts.platform.to_account_info(),
            },
            signer,
        ))?;

        emit!(StaleVaultBurned {
            vault:  ctx.accounts.stale_vault.key(),
            mint:   ctx.accounts.stale_mint.key(),
            amount,
        });
        Ok(())
    }

    /// Admin-only cleanup: force-marks a stale (pre-migration) StakeEntry inactive
    /// without moving any tokens. For StakeEntry records whose backing vault no
    /// longer matches the platform's current stake_token_mint (orphaned by
    /// `set_token_mints`) — these can never be resolved through the normal
    /// `unstake()` path since its vault-mint constraint now points at the new
    /// mint. Pair with `burn_stale_vault` for the orphaned vault that actually
    /// held these entries' tokens.
    pub fn void_stale_stake(ctx: Context<AdminStakeAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(ctx.accounts.stake_entry.is_active, StakingError::StakeNotActive);
        ctx.accounts.stake_entry.is_active = false;
        emit!(StaleStakeVoided {
            stake_entry: ctx.accounts.stake_entry.key(),
            owner:       ctx.accounts.stake_entry.owner,
            amount:      ctx.accounts.stake_entry.amount,
        });
        Ok(())
    }

    /// Admin-only, one-time cleanup after the mint migration: zeroes a user's stale
    /// accumulated stats (staked/earned/referral/team totals) left over from the
    /// retired pre-migration token, giving them a clean slate under the new mint.
    /// Leaves identity fields (owner, referrer, is_blocked, registered_at) and
    /// `stake_count` (a monotonic PDA-seed counter — resetting it would risk
    /// colliding with an already-existing StakeEntry PDA on the user's next stake)
    /// untouched.
    pub fn reset_user_account(ctx: Context<AdminUserAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        let u = &mut ctx.accounts.user_account;
        u.total_staked           = 0;
        u.total_rewards_earned   = 0;
        u.total_referral_rewards = 0;
        u.referral_count         = 0;
        u.team_size              = 0;
        u.team_total_staked      = 0;
        // Also clear the referrer link itself — a full fresh-start reset, not just
        // the accumulated stats. Future stakes from this account pay no upline
        // referral commission until the user registers a new referrer (registration
        // is one-time, so in practice this account simply has no referrer going
        // forward — matches the "wipe everything" intent this was run for).
        u.referrer = None;
        emit!(UserAccountReset { user: u.owner });
        Ok(())
    }

    /// Admin-only cleanup: closes an empty UserAccount PDA, reclaiming its
    /// rent-exempt SOL to the admin and decrementing platform.total_users so the
    /// count reflects reality again. Requires total_staked == 0 as a safety
    /// check — refuses to close an account that still has real value tied to it.
    pub fn close_user_account(ctx: Context<CloseUserAccount>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(ctx.accounts.user_account.total_staked == 0, StakingError::InvalidAmount);
        ctx.accounts.platform.total_users = ctx.accounts.platform.total_users.saturating_sub(1);
        emit!(UserAccountClosed { user: ctx.accounts.user_account.owner });
        Ok(())
    }

    /// Admin-only cleanup: closes an inactive StakeEntry PDA, reclaiming its
    /// rent-exempt SOL to the admin. Requires is_active == false — refuses to
    /// close a stake that's still live (real principal a user could still
    /// unstake). Closing (rather than just voiding) also removes the historical
    /// `total_claimed` figure that voiding alone leaves behind, which was still
    /// being summed into wallet-level "Total Claimed" displays after a reset.
    pub fn close_stake_entry(ctx: Context<CloseStakeEntry>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!(!ctx.accounts.stake_entry.is_active, StakingError::StakeNotActive);
        emit!(StakeEntryClosed {
            stake_entry: ctx.accounts.stake_entry.key(),
            owner:       ctx.accounts.stake_entry.owner,
        });
        Ok(())
    }

    pub fn block_user(ctx: Context<AdminUserAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.user_account.is_blocked = true;
        emit!(UserBlocked { user: ctx.accounts.user_account.owner });
        Ok(())
    }

    pub fn unblock_user(ctx: Context<AdminUserAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.user_account.is_blocked = false;
        emit!(UserUnblocked { user: ctx.accounts.user_account.owner });
        Ok(())
    }

    pub fn toggle_pause(ctx: Context<AdminAction>) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.platform.is_paused = !ctx.accounts.platform.is_paused;
        emit!(PlatformPauseToggled { is_paused: ctx.accounts.platform.is_paused });
        Ok(())
    }

    pub fn set_lock_period_apy(ctx: Context<AdminAction>, index: u8, apy: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!((index as usize) < 1, StakingError::InvalidLockPeriod);
        require!(apy <= MAX_APY_BPS, StakingError::APYTooHigh);
        ctx.accounts.platform.base_apy[index as usize] = apy;
        emit!(LockPeriodAPYUpdated { index, apy });
        Ok(())
    }

    pub fn set_batch_apy(ctx: Context<AdminAction>, apy_values: [u64; 1]) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        for apy in apy_values.iter() {
            require!(*apy <= MAX_APY_BPS, StakingError::APYTooHigh);
        }
        ctx.accounts.platform.base_apy = apy_values;
        for (i, apy) in apy_values.iter().enumerate() {
            emit!(LockPeriodAPYUpdated { index: i as u8, apy: *apy });
        }
        Ok(())
    }

    /// Update a single Team Target Bonus tier (index 0–9).
    pub fn set_team_target_tier(ctx: Context<AdminAction>, index: u8, min_team_staked: u64, bonus_bps: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        require!((index as usize) < 10, StakingError::InvalidTierIndex);
        require!(bonus_bps <= 1000, StakingError::TeamBonusTooHigh);   // max 10 %
        ctx.accounts.platform.team_tier_min_staked[index as usize] = min_team_staked;
        ctx.accounts.platform.team_tier_bonus_bps[index as usize]  = bonus_bps;
        emit!(TeamTargetTierUpdated { index, min_team_staked, bonus_bps });
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // OWNERSHIP
    // ─────────────────────────────────────────────────────────────────────────────

    /// Permanently renounce admin ownership in exchange for a perpetual 25 % passive fee.
    /// - The caller (current authority) becomes `fee_recipient` and loses all admin privileges.
    /// - `platform.authority` is zeroed out so all `AdminAction` checks fail going forward.
    /// - Every subsequent claim / compound sends 25 % of gross reward to `fee_recipient` from pool.
    /// - The 1 % platform fee on all operations is waived after renouncement.
    /// - Irreversible.
    pub fn renounce_ownership(ctx: Context<RenounceOwnership>) -> Result<()> {
        let p = &mut ctx.accounts.platform;
        require!(ctx.accounts.authority.key() == p.authority, StakingError::Unauthorized);
        require!(!p.is_renounced, StakingError::AlreadyRenounced);
        let former_owner = p.authority;
        p.fee_recipient  = former_owner;
        p.is_renounced   = true;
        p.authority      = Pubkey::default(); // zeroes out admin access
        emit!(OwnershipRenounced {
            former_owner,
            timestamp: Clock::get()?.unix_timestamp,
        });
        Ok(())
    }

    /// Admin / indexer crank: set a user's team_size and team_total_staked.
    /// Called after on-chain stake / unstake events are processed off-chain.
    pub fn update_user_team_stats(ctx: Context<AdminUserAction>, team_size: u64, team_total_staked: u64) -> Result<()> {
        require!(ctx.accounts.authority.key() == ctx.accounts.platform.authority, StakingError::Unauthorized);
        ctx.accounts.user_account.team_size         = team_size;
        ctx.accounts.user_account.team_total_staked = team_total_staked;
        emit!(UserTeamStatsUpdated {
            user: ctx.accounts.user_account.owner,
            team_size,
            team_total_staked,
        });
        Ok(())
    }

    /// One-time migration: write the canonical PDA bump into platform.bump.
    /// The initial deployment omitted p.bump = ctx.bumps.platform in initialize,
    /// leaving bump=0 in every existing platform account. After this call,
    /// all `bump = platform.bump` constraints resolve to the correct PDA.
    pub fn fix_bump(ctx: Context<FixBump>) -> Result<()> {
        require!(
            ctx.accounts.authority.key() == ctx.accounts.platform.authority,
            StakingError::Unauthorized
        );
        ctx.accounts.platform.bump = ctx.bumps.platform;
        Ok(())
    }
}

// ===== ACCOUNT STRUCTS =====

#[account]
pub struct Platform {
    // ── Core fields (same byte-order as deployed v1) ──────────────────────────
    pub authority:            Pubkey,
    pub reward_token_mint:    Pubkey,
    pub stake_token_mint:     Pubkey,
    pub reward_rate:          u64,
    pub referral_reward_rate: u64,
    pub total_staked:         u64,
    pub total_users:          u64,
    pub reward_pool_balance:  u64,
    pub is_paused:            bool,
    pub base_apy:             [u64; 1],
    pub team_tier_min_staked: [u64; 10],
    pub team_tier_bonus_bps:  [u64; 10],
    pub total_burned:         u64,
    // Unused — the halving mechanic was removed. Kept for backward-compatible
    // account byte-layout with the currently deployed v1 program; do not repurpose.
    pub halving_epoch:        u64,
    pub halving_start_time:   i64,
    pub is_renounced:         bool,
    pub fee_recipient:        Pubkey,
    pub total_fees_collected: u64,
    pub bump:                 u8,   // ← kept LAST among v1 fields (backward-compat)
    // ── v2 fields (read as 0 from existing accounts; 600-byte space has room) ─
    pub total_reserve:           u64,
    pub total_emission_released: u64,
    pub emission_start_time:     i64,
    pub annual_emission:         u64,
    pub burn_bps:                u64,
    // ── v3 field (reads as [0;10] from existing accounts; falls back to compile-time const) ──
    pub referral_percentages:    [u64; 10],
    // ── v4 field: incremental emission-release clock (see release_emission) ──
    pub last_release_time:       i64,
    // ── v5 fields (read as 0 from the existing account; set lazily) ──────────
    /// First time any v5 instruction ran. Stake entries created before it are
    /// "legacy": their compounds were never credited upline, so unstake does not
    /// debit the upline for them (see unstake).
    pub v5_activated_at:         i64,
    /// Team Target Reward budget window (see TEAM_REWARD_WINDOW_*).
    pub team_window_start:       i64,
    pub team_window_budget:      u64,
    pub team_window_paid:        u64,
    pub team_rewards_paid_total: u64,
}
// space: 8 disc + 371 (v1) + 40 (v2) + 80 (v3) + 8 (v4) + 40 (v5) = 547 — fits in 600
pub const PLATFORM_SPACE: usize = 600;

#[account]
pub struct UserAccount {
    pub owner:                  Pubkey,
    pub total_staked:           u64,
    pub total_rewards_earned:   u64,
    pub total_referral_rewards: u64,
    pub referrer:               Option<Pubkey>,
    pub referral_count:         u64,
    pub is_blocked:             bool,
    pub registered_at:          i64,
    pub team_size:              u64,
    pub team_total_staked:      u64,
    pub stake_count:            u64,  // monotonic counter — used as stake PDA seed (prevents same-block collision)
    pub bump:                   u8,
}
// space: 8 + 32 + 8+8+8 + 33 + 8 + 1 + 8 + 8+8+8 + 1 = 139
pub const USER_ACCOUNT_SPACE: usize = 152;   // +13 bytes safety padding

#[account]
pub struct StakeEntry {
    pub owner:             Pubkey,
    pub amount:            u64,
    pub lock_period_index: u8,
    pub staked_at:         i64,
    pub unlock_at:         i64,
    pub last_claim_at:     i64,
    pub total_claimed:     u64,
    pub is_active:         bool,
    pub apy:               u64,
    pub stake_id:          u64,  // stored so claim/compound/unstake can re-derive the PDA seed
    pub bump:              u8,
}

/// One per (wallet, tier) — its existence is the "already claimed" flag for the
/// one-time Team Target Reward (see claim_team_target_reward). `amount` is the
/// entitlement locked in at claim time; `paid` grows as the 30-day pool budget
/// allows (claim_team_target_remainder) until it reaches `amount`.
#[account]
pub struct TeamRewardClaim {
    pub owner:        Pubkey,
    pub tier_index:   u8,
    pub amount:       u64,
    pub paid:         u64,
    pub claimed_at:   i64,
    pub last_paid_at: i64,
    pub bump:         u8,
}
// space: 8 disc + 32 + 1 + 8 + 8 + 8 + 8 + 1 = 74
pub const TEAM_REWARD_CLAIM_SPACE: usize = 8 + 32 + 1 + 8 + 8 + 8 + 8 + 1;

// ===== CONTEXT STRUCTS =====

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(init, payer = authority, space = PLATFORM_SPACE, seeds = [b"platform"], bump)]
    pub platform:          Account<'info, Platform>,
    #[account(mut)]
    pub authority:         Signer<'info>,
    pub reward_token_mint: Account<'info, Mint>,
    pub stake_token_mint:  Account<'info, Mint>,
    pub system_program:    Program<'info, System>,
    pub token_program:     Program<'info, Token>,
    pub rent:              Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct FundRewardPool<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:             Account<'info, Platform>,
    #[account(mut)]
    pub authority:            Signer<'info>,
    #[account(mut,
        constraint = funder_token_account.mint == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub funder_token_account: Account<'info, TokenAccount>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:         Account<'info, TokenAccount>,
    pub token_program:        Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RefundRewardPool<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:                  Account<'info, Platform>,
    pub authority:                 Signer<'info>,
    #[account(mut,
        constraint = authority_token_account.owner == authority.key() @ StakingError::InvalidUserAccount,
        constraint = authority_token_account.mint  == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub authority_token_account:   Account<'info, TokenAccount>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:              Account<'info, TokenAccount>,
    pub token_program:             Program<'info, Token>,
}

#[derive(Accounts)]
pub struct DepositReserve<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:             Account<'info, Platform>,
    #[account(mut)]
    pub authority:            Signer<'info>,
    #[account(mut,
        constraint = funder_token_account.mint == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub funder_token_account: Account<'info, TokenAccount>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reserve_vault:        Account<'info, TokenAccount>,
    pub token_program:        Program<'info, Token>,
}

#[derive(Accounts)]
pub struct ReleaseEmission<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:     Account<'info, Platform>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reserve_vault: Account<'info, TokenAccount>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:  Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RegisterUser<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:     Account<'info, Platform>,
    #[account(init, payer = owner, space = USER_ACCOUNT_SPACE,
        seeds = [b"user", owner.key().as_ref()], bump)]
    pub user_account: Account<'info, UserAccount>,
    /// CHECK: manually validated in the handler only when the `referrer` instruction
    /// arg is Some — must be the referrer's own UserAccount PDA, owned by this program,
    /// with total_staked > 0 (an already-active staker). Ignored entirely when referrer
    /// is None (admin-only registration) — any account (e.g. a placeholder) may be
    /// passed in that case since it is never read.
    pub referrer_account: UncheckedAccount<'info>,
    #[account(mut)]
    pub owner:        Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Stake<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:           Box<Account<'info, Platform>>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:       Box<Account<'info, UserAccount>>,
    #[account(init, payer = owner, space = 8+32+8+1+8+8+8+8+1+8+8+1,
        seeds = [b"stake", owner.key().as_ref(), &user_account.stake_count.to_le_bytes()], bump)]
    pub stake_entry:        Box<Account<'info, StakeEntry>>,
    #[account(mut,
        constraint = user_token_account.owner == owner.key() @ StakingError::InvalidUserAccount,
        constraint = user_token_account.mint  == platform.stake_token_mint @ StakingError::InvalidMint)]
    pub user_token_account: Box<Account<'info, TokenAccount>>,
    #[account(mut,
        associated_token::mint      = platform.stake_token_mint,
        associated_token::authority = platform)]
    pub stake_vault:        Box<Account<'info, TokenAccount>>,
    /// Receives the 0.01% platform fee — the authority's ATA normally, or the
    /// fee_recipient's ATA after renouncement (fee still applies post-renounce).
    #[account(mut,
        constraint = (
            (platform.is_renounced  && admin_stake_account.owner == platform.fee_recipient) ||
            (!platform.is_renounced && admin_stake_account.owner == platform.authority)
        ) @ StakingError::InvalidAdminAccount,
        constraint = admin_stake_account.mint  == platform.stake_token_mint @ StakingError::InvalidMint)]
    pub admin_stake_account: Box<Account<'info, TokenAccount>>,
    /// Reward vault — pays multi-level referral rewards on stake (via remaining_accounts).
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault: Box<Account<'info, TokenAccount>>,
    #[account(mut)]
    pub owner:              Signer<'info>,
    pub token_program:      Program<'info, Token>,
    pub system_program:     Program<'info, System>,
    // remaining_accounts: pairs of [UserAccount PDA (mut), reward ATA (mut)] — up to 10 levels
}

#[derive(Accounts)]
pub struct ClaimRewards<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:            Box<Account<'info, Platform>>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:        Box<Account<'info, UserAccount>>,
    // PDA seed verification: proves this entry was created via stake() for this owner
    #[account(mut,
        seeds = [b"stake", owner.key().as_ref(), &stake_entry.stake_id.to_le_bytes()],
        bump = stake_entry.bump,
        has_one = owner @ StakingError::InvalidUserAccount)]
    pub stake_entry:         Box<Account<'info, StakeEntry>>,
    #[account(mut,
        constraint = user_token_account.owner == owner.key() @ StakingError::InvalidUserAccount,
        constraint = user_token_account.mint  == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub user_token_account:  Box<Account<'info, TokenAccount>>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:        Box<Account<'info, TokenAccount>>,
    /// Receives the 0.01% platform fee — the authority's ATA normally, or the
    /// fee_recipient's ATA after renouncement (fee still applies post-renounce).
    #[account(mut,
        constraint = (
            (platform.is_renounced  && admin_reward_account.owner == platform.fee_recipient) ||
            (!platform.is_renounced && admin_reward_account.owner == platform.authority)
        ) @ StakingError::InvalidAdminAccount,
        constraint = admin_reward_account.mint == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub admin_reward_account:          Box<Account<'info, TokenAccount>>,
    /// Reward token mint — required for the 1:1 burn CPI
    #[account(mut, constraint = reward_token_mint.key() == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub reward_token_mint:             Box<Account<'info, Mint>>,
    pub owner:               Signer<'info>,
    pub token_program:       Program<'info, Token>,
}

#[derive(Accounts)]
pub struct CompoundRewards<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:             Box<Account<'info, Platform>>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:         Box<Account<'info, UserAccount>>,
    #[account(mut,
        seeds = [b"stake", owner.key().as_ref(), &stake_entry.stake_id.to_le_bytes()],
        bump = stake_entry.bump,
        has_one = owner @ StakingError::InvalidUserAccount)]
    pub stake_entry:          Box<Account<'info, StakeEntry>>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:         Box<Account<'info, TokenAccount>>,
    /// Receives the 0.01% platform fee — the authority's ATA normally, or the
    /// fee_recipient's ATA after renouncement (fee still applies post-renounce).
    #[account(mut,
        constraint = (
            (platform.is_renounced  && admin_reward_account.owner == platform.fee_recipient) ||
            (!platform.is_renounced && admin_reward_account.owner == platform.authority)
        ) @ StakingError::InvalidAdminAccount,
        constraint = admin_reward_account.mint == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub admin_reward_account:          Box<Account<'info, TokenAccount>>,
    /// Reward token mint — required for the 1:1 burn CPI
    #[account(mut, constraint = reward_token_mint.key() == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub reward_token_mint:             Box<Account<'info, Mint>>,
    pub owner:                Signer<'info>,
    pub token_program:        Program<'info, Token>,
}

#[derive(Accounts)]
pub struct Unstake<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:            Box<Account<'info, Platform>>,
    #[account(mut, seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:        Box<Account<'info, UserAccount>>,
    #[account(mut,
        seeds = [b"stake", owner.key().as_ref(), &stake_entry.stake_id.to_le_bytes()],
        bump = stake_entry.bump,
        has_one = owner @ StakingError::InvalidUserAccount)]
    pub stake_entry:         Box<Account<'info, StakeEntry>>,
    #[account(mut,
        constraint = user_token_account.owner == owner.key() @ StakingError::InvalidUserAccount,
        constraint = user_token_account.mint  == platform.stake_token_mint @ StakingError::InvalidMint)]
    pub user_token_account:  Box<Account<'info, TokenAccount>>,
    #[account(mut,
        associated_token::mint      = platform.stake_token_mint,
        associated_token::authority = platform)]
    pub stake_vault:         Box<Account<'info, TokenAccount>>,
    /// Receives the 0.01% platform fee — the authority's ATA normally, or the
    /// fee_recipient's ATA after renouncement (fee still applies post-renounce).
    #[account(mut,
        constraint = (
            (platform.is_renounced  && admin_stake_account.owner == platform.fee_recipient) ||
            (!platform.is_renounced && admin_stake_account.owner == platform.authority)
        ) @ StakingError::InvalidAdminAccount,
        constraint = admin_stake_account.mint  == platform.stake_token_mint @ StakingError::InvalidMint)]
    pub admin_stake_account: Box<Account<'info, TokenAccount>>,
    pub owner:               Signer<'info>,
    pub token_program:       Program<'info, Token>,
}

#[derive(Accounts)]
#[instruction(tier_index: u8)]
pub struct ClaimTeamTargetReward<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:            Box<Account<'info, Platform>>,
    #[account(seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:        Box<Account<'info, UserAccount>>,
    /// Created here — `init` fails if this tier was already claimed by this wallet.
    #[account(init, payer = owner, space = TEAM_REWARD_CLAIM_SPACE,
        seeds = [b"team_reward", owner.key().as_ref(), &[tier_index]], bump)]
    pub team_reward_claim:   Box<Account<'info, TeamRewardClaim>>,
    #[account(mut,
        constraint = user_token_account.owner == owner.key() @ StakingError::InvalidUserAccount,
        constraint = user_token_account.mint  == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub user_token_account:  Box<Account<'info, TokenAccount>>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:        Box<Account<'info, TokenAccount>>,
    #[account(mut)]
    pub owner:               Signer<'info>,
    pub token_program:       Program<'info, Token>,
    pub system_program:      Program<'info, System>,
}

#[derive(Accounts)]
pub struct SyncTeamTiers<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform: Box<Account<'info, Platform>>,
}

#[derive(Accounts)]
#[instruction(tier_index: u8)]
pub struct ClaimTeamTargetRemainder<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:            Box<Account<'info, Platform>>,
    #[account(seeds = [b"user", owner.key().as_ref()], bump = user_account.bump)]
    pub user_account:        Box<Account<'info, UserAccount>>,
    /// Must already exist (created by claim_team_target_reward) for this wallet + tier.
    #[account(mut,
        seeds = [b"team_reward", owner.key().as_ref(), &[tier_index]], bump = team_reward_claim.bump,
        constraint = team_reward_claim.owner == owner.key() @ StakingError::InvalidUserAccount)]
    pub team_reward_claim:   Box<Account<'info, TeamRewardClaim>>,
    #[account(mut,
        constraint = user_token_account.owner == owner.key() @ StakingError::InvalidUserAccount,
        constraint = user_token_account.mint  == platform.reward_token_mint @ StakingError::InvalidMint)]
    pub user_token_account:  Box<Account<'info, TokenAccount>>,
    #[account(mut,
        associated_token::mint      = platform.reward_token_mint,
        associated_token::authority = platform)]
    pub reward_vault:        Box<Account<'info, TokenAccount>>,
    pub owner:               Signer<'info>,
    pub token_program:       Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RenounceOwnership<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:  Account<'info, Platform>,
    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct AdminAction<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:  Account<'info, Platform>,
    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct BurnStaleVault<'info> {
    #[account(seeds = [b"platform"], bump = platform.bump)]
    pub platform:  Account<'info, Platform>,
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mut,
        constraint = stale_vault.owner == platform.key() @ StakingError::InvalidVault,
        constraint = stale_vault.mint  != platform.stake_token_mint  @ StakingError::InvalidMint,
        constraint = stale_vault.mint  != platform.reward_token_mint @ StakingError::InvalidMint)]
    pub stale_vault: Account<'info, TokenAccount>,
    #[account(mut, address = stale_vault.mint)]
    pub stale_mint:  Account<'info, Mint>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct AdminStakeAction<'info> {
    #[account(seeds = [b"platform"], bump = platform.bump)]
    pub platform:     Account<'info, Platform>,
    #[account(mut)]
    pub stake_entry:  Account<'info, StakeEntry>,
    pub authority:    Signer<'info>,
}

#[derive(Accounts)]
pub struct AdminUserAction<'info> {
    #[account(seeds = [b"platform"], bump = platform.bump)]
    pub platform:     Account<'info, Platform>,
    #[account(mut)]
    pub user_account: Account<'info, UserAccount>,
    pub authority:    Signer<'info>,
}

#[derive(Accounts)]
pub struct CloseUserAccount<'info> {
    #[account(mut, seeds = [b"platform"], bump = platform.bump)]
    pub platform:     Account<'info, Platform>,
    #[account(mut, close = authority)]
    pub user_account: Account<'info, UserAccount>,
    #[account(mut)]
    pub authority:    Signer<'info>,
}

#[derive(Accounts)]
pub struct CloseStakeEntry<'info> {
    #[account(seeds = [b"platform"], bump = platform.bump)]
    pub platform:    Account<'info, Platform>,
    #[account(mut, close = authority)]
    pub stake_entry: Account<'info, StakeEntry>,
    #[account(mut)]
    pub authority:   Signer<'info>,
}

/// Used only by fix_bump — uses canonical `bump` (not stored platform.bump) so
/// the seeds constraint passes even when platform.bump == 0.
#[derive(Accounts)]
pub struct FixBump<'info> {
    #[account(mut, seeds = [b"platform"], bump)]
    pub platform:  Account<'info, Platform>,
    pub authority: Signer<'info>,
}

// ===== EVENTS =====

#[event] pub struct RewardPoolFunded       { pub authority: Pubkey, pub amount: u64, pub total_pool: u64 }
#[event] pub struct RewardPoolRefunded     { pub authority: Pubkey, pub amount: u64, pub remaining: u64 }
#[event] pub struct ReserveDeposited       { pub authority: Pubkey, pub amount: u64, pub total_reserve: u64 }
#[event] pub struct EmissionReleased       { pub amount: u64, pub total_released: u64, pub remaining: u64 }
#[event] pub struct AnnualEmissionUpdated  { pub annual_emission: u64 }
#[event] pub struct BurnBpsUpdated         { pub burn_bps: u64 }
#[event] pub struct UserRegistered         { pub user: Pubkey, pub referrer: Option<Pubkey>, pub timestamp: i64 }
#[event] pub struct TokensStaked           { pub user: Pubkey, pub amount: u64, pub fee: u64, pub lock_period: u64, pub unlock_at: i64, pub apy: u64 }
#[event] pub struct RewardsClaimed         { pub user: Pubkey, pub amount: u64, pub fee: u64, pub timestamp: i64 }
#[event] pub struct RewardsCompounded      { pub user: Pubkey, pub amount: u64, pub fee: u64, pub new_stake: u64, pub timestamp: i64 }
#[event] pub struct TokensUnstaked         { pub user: Pubkey, pub amount: u64, pub fee: u64, pub timestamp: i64 }
#[event] pub struct ReferralReward         { pub staker: Pubkey, pub referrer: Pubkey, pub amount: u64, pub level: u8 }
#[event] pub struct ClaimReferralPaid      { pub claimant: Pubkey, pub referrer: Pubkey, pub level: u8, pub amount: u64 }
#[event] pub struct ReferralRateUpdated    { pub new_rate: u64 }
#[event] pub struct LockPeriodAPYUpdated   { pub index: u8, pub apy: u64 }
#[event] pub struct UserBlocked            { pub user: Pubkey }
#[event] pub struct UserUnblocked          { pub user: Pubkey }
#[event] pub struct PlatformPauseToggled   { pub is_paused: bool }
#[event] pub struct TeamTargetTierUpdated  { pub index: u8, pub min_team_staked: u64, pub bonus_bps: u64 }
#[event] pub struct TeamBonusApplied       { pub user: Pubkey, pub bonus_amount: u64 }
#[event] pub struct UserTeamStatsUpdated   { pub user: Pubkey, pub team_size: u64, pub team_total_staked: u64 }
#[event] pub struct TokensBurned           { pub user: Pubkey, pub burn_amount: u64, pub total_burned: u64 }
#[event] pub struct OwnershipRenounced     { pub former_owner: Pubkey, pub timestamp: i64 }
#[event] pub struct RenounceFeeCollected       { pub recipient: Pubkey, pub claimant: Pubkey, pub fee_amount: u64, pub total_fees_collected: u64 }
#[event] pub struct ReferralPercentagesUpdated { pub percentages: [u64; 10] }
#[event] pub struct TokenMintsUpdated      { pub stake_token_mint: Pubkey, pub reward_token_mint: Pubkey }
#[event] pub struct PlatformStatsReset     { pub authority: Pubkey }
#[event] pub struct StaleVaultBurned       { pub vault: Pubkey, pub mint: Pubkey, pub amount: u64 }
#[event] pub struct StaleStakeVoided       { pub stake_entry: Pubkey, pub owner: Pubkey, pub amount: u64 }
#[event] pub struct UserAccountReset       { pub user: Pubkey }
#[event] pub struct UserAccountClosed      { pub user: Pubkey }
#[event] pub struct StakeEntryClosed       { pub stake_entry: Pubkey, pub owner: Pubkey }
#[event] pub struct TeamTargetRewardClaimed { pub user: Pubkey, pub tier_index: u8, pub min_team_staked: u64, pub downline_staked: u64, pub amount: u64, pub paid: u64, pub timestamp: i64 }
#[event] pub struct TeamTargetRemainderPaid { pub user: Pubkey, pub tier_index: u8, pub paid: u64, pub remaining: u64, pub timestamp: i64 }

// ===== ERRORS =====

#[error_code]
pub enum StakingError {
    #[msg("Platform is paused")]                          PlatformPaused,
    #[msg("Unauthorized")]                                Unauthorized,
    #[msg("Invalid amount")]                              InvalidAmount,
    #[msg("Invalid lock period")]                         InvalidLockPeriod,
    #[msg("Lock period is still active")]                 LockPeriodActive,
    #[msg("Stake is not active")]                         StakeNotActive,
    #[msg("No rewards to claim")]                         NoRewardsToClaim,
    #[msg("Insufficient reward pool")]                    InsufficientRewardPool,
    #[msg("Claim too early - wait 6 hours")]              ClaimTooEarly,
    #[msg("User is blocked")]                             UserBlocked,
    #[msg("Overflow error")]                              OverflowError,
    #[msg("Invalid admin fee account")]                   InvalidAdminAccount,
    #[msg("Invalid token mint")]                          InvalidMint,
    #[msg("Invalid tier index (0-9)")]                    InvalidTierIndex,
    #[msg("Team bonus BPS exceeds maximum")]              TeamBonusTooHigh,
    // Security additions
    #[msg("Cannot refer yourself")]                       SelfReferral,
    #[msg("Referrer account does not match referrer key")] ReferrerMismatch,
    #[msg("Invalid vault account")]                       InvalidVault,
    #[msg("Invalid user token account")]                  InvalidUserAccount,
    #[msg("APY exceeds maximum allowed value")]           APYTooHigh,
    #[msg("Ownership has already been renounced")]        AlreadyRenounced,
    #[msg("Fee recipient token account does not match")]  InvalidFeeRecipient,
    #[msg("Deposit amount below minimum (0.1 FBiT)")]     BelowMinDeposit,
    #[msg("Deposit amount above maximum (250 M FBiT)")]   AboveMaxDeposit,
    #[msg("Reserve vault not funded yet")]                ReserveNotFunded,
    #[msg("No emission available to release yet")]        NoEmissionAvailable,
    #[msg("Annual emission not configured")]              AnnualEmissionNotSet,
    #[msg("Burn BPS exceeds maximum (5000 = 50%)")]       BurnBpsTooHigh,
    #[msg("Stake amount is below minimum (0.1 FBiT)")]    BelowMinStake,
    #[msg("Stake amount exceeds maximum (250M FBiT)")]    AboveMaxStake,
    #[msg("Invalid referral token account")]               InvalidReferralATA,
    #[msg("A valid referrer is required to register")]     ReferrerRequired,
    #[msg("Total referral BPS exceeds 50% maximum")]       ReferralPercentagesTooHigh,
    #[msg("Referrer must have an active stake before their link can be used")] ReferrerNotActive,
    // v5 — appended at the end so every existing error code keeps its number.
    #[msg("Upline chain incomplete - every referral ancestor (up to 10 levels) must be included")] IncompleteUplineChain,
    #[msg("Upline account does not match the on-chain referral chain")] InvalidUplineAccount,
    #[msg("Team target not reached for this tier (downline stake, own stake excluded)")] TeamTargetNotReached,
    #[msg("An active stake of your own is required")]       NoActiveStake,
    #[msg("Your own active stake must be at least the Team Target Reward amount")] OwnStakeBelowReward,
    #[msg("This month's Team Target Reward budget is used up - the rest is paid in the next 30-day window")] TeamRewardBudgetExhausted,
    #[msg("This Team Target Reward has already been paid in full")] TeamRewardFullyPaid,
}

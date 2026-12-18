#![no_std]
//! # InvestmentVault Contract
//!
//! ## Cross-Contract Trust Boundaries (#22)
//!
//! This contract makes cross-contract calls to the ProjectRegistry via the imported WASM interface.
//!
//! ### Trust Assumptions:
//! - The vault trusts the registry to return valid ProjectData with legitimate owner addresses
//! - The vault trusts the registry's total_projects() return value for iteration
//! - A compromised or malicious registry could return manipulated data
//!
//! ### Mitigations:
//! - Registry address is validated at construction via total_projects() call
//! - Registry can only be changed by admin via set_registry() which re-validates
//! - Tests include scenarios for unexpected registry responses (e.g., zero address owner)
//! - Consider using a registry interface trait with known-good implementations
//!
//! ## i128 Arithmetic and Overflow Protection (#25)
//!
//! All financial calculations use i128. Soroban runtime includes overflow checks enabled
//! via `overflow-checks = true` in Cargo.toml profile.release.
//!
//! ### Overflow Behavior:
//! - Arithmetic overflow triggers a panic and transaction revert
//! - Maximum safe deposit: 1 billion USDC (MAX_DEPOSIT constant)
//! - Share calculations use proportional ratios: shares = usdc * total_shares / total_assets
//! - Yield accumulator scaled by 1e18 (YIELD_SCALE) for precision
//!
//! ### Maximum Safe Values:
//! - Single deposit: 1,000,000,000 USDC (1 billion, 7 decimals = 1e16)
//! - Total vault assets: Theoretically up to i128::MAX / 1e18 for yield calculations
//! - In practice, economic limits constrain values well below overflow thresholds
//!
//! ### Critical Path Arithmetic:
//! - deposit(): usdc_amount * total_shares / total_assets (checked)
//! - withdraw(): shares_amount * total_assets / total_shares (checked)
//! - receive_yield(): amount * YIELD_SCALE / total_shares (checked)
//!
use soroban_sdk::{
    contract, contractimpl, contractmeta, panic_with_error, Address, Bytes, BytesN, Env,
    MuxedAddress, String, Vec,
};

// Build metadata per SEP-55 (#751).
contractmeta!(
    key = "source_repo",
    val = "https://github.com/Heliobond/contracts"
);
contractmeta!(key = "contract_name", val = "investment_vault");
use stellar_access::ownable::{
    get_owner, set_owner, transfer_ownership as ownable_transfer_ownership, Ownable,
};
use stellar_macros::only_owner;
use stellar_tokens::fungible::burnable::FungibleBurnable;
use stellar_tokens::fungible::{Base, FungibleToken};

/// Maximum single deposit: 1 billion USDC (7 decimals) — prevents i128 overflow
/// in share calculations and caps single-user concentration risk (#112).
const MAX_DEPOSIT: i128 = 1_000_000_000 * 10_000_000;

/// Minimum deposit amount: 100 USDC (7 decimals) — prevents dust attacks that
/// could manipulate share price via rounding or inflate storage costs (#13).
const MIN_DEPOSIT: i128 = 100_0000000;

/// Minimum withdraw shares amount: 100 shares — prevents dust redemptions that
/// could be used for griefing or disproportionate gas costs (#13).
const MIN_WITHDRAW: i128 = 100_0000000;

/// Scaling factor for the yield-per-share accumulator (#125).
/// Large enough to preserve precision when total_shares >> yield amount.
const YIELD_SCALE: i128 = 1_000_000_000_000_000_000; // 1e18

/// Basis points deducted from each deposit as an insurance premium (#135).
/// 50 bps = 0.5 % of deposit amount.
const INSURANCE_PREMIUM_BPS: i128 = 50;

/// Basis-point denominator (100 bps = 1 whole unit). Used to convert bps
/// fractions into decimal multipliers throughout the vault (#387).
const BPS_SCALE: i128 = 10_000;

/// Upper bound for credit-quality and green-impact score inputs (#386).
const MAX_SCORE: u32 = 100;

/// Maximum total supply of HBS shares (7 decimals) (#20).
///
/// The vault's deposit mechanism already naturally limits supply based on USDC
/// liquidity, but an explicit cap provides a predictable upper bound for
/// integrators and rules out theoretical infinite minting. Set well above
/// MAX_DEPOSIT (a single deposit can mint at most ~MAX_DEPOSIT shares) so
/// ordinary single deposits are never affected by it in practice; it only
/// bites once accumulated supply across many deposits approaches the cap.
const MAX_HBS_SUPPLY: i128 = 10_000_000_000 * 10_000_000; // 10 billion shares
const MAX_MULTISIG_SIGNERS: u32 = 10;
/// Maximum number of projects iterated by `compact_storage`.
/// The function loops over 1..=total_projects(), so this cap keeps CPU and
/// ledger-read budgets predictable regardless of registry size.
const MAX_COMPACT_STORAGE_PROJECTS: u32 = 100;
const STATE_VERSION: u32 = 1;

/// Default per-project investment cap: 5 million USDC (7 decimals) (#32).
/// Prevents over-concentration of vault funds in a single project.
/// Overridable per-deployment via `set_max_investment_per_project`.
const MAX_INVESTMENT_PER_PROJECT: i128 = 5_000_000 * 10_000_000;

/// # Relationship between `MAX_DEPOSIT`, `MAX_HBS_SUPPLY`, and
/// # `MAX_INVESTMENT_PER_PROJECT` (#886)
///
/// These three caps are independent knobs that together define the vault's
/// capacity model. This block records the intended invariants so a future
/// change to any one value can be validated against the others:
///
/// ## 1. Share-supply headroom (`MAX_HBS_SUPPLY > MAX_DEPOSIT`)
///
/// A single deposit mints at most ≈ MAX_DEPOSIT new shares (1-to-1 at vault
/// inception, potentially less as the share price rises). MAX_HBS_SUPPLY is
/// intentionally set 10× higher (10 bn vs 1 bn) so the per-depositor cap is
/// never the binding constraint in practice; only cumulative vault growth
/// across many depositors can hit the supply ceiling.
///
/// Invariant: `MAX_HBS_SUPPLY > MAX_DEPOSIT`
/// Verified by the `cap_invariants` test module.
///
/// ## 2. Overflow safety (`MAX_DEPOSIT * MAX_SCORE` fits in i128)
///
/// Several code paths multiply a USDC amount by a score or bps value.
/// The worst-case product at the deposit ceiling is:
///   MAX_DEPOSIT (1e16) × MAX_SCORE (100) = 1e18
/// i128::MAX ≈ 1.7 × 10^38, so there is roughly 20 orders of magnitude of
/// headroom before any single-step multiplication on a capped deposit can
/// overflow, even after accounting for YIELD_SCALE (1e18) multiplications in
/// `claim_yield`.
///
/// Invariant: `MAX_DEPOSIT.checked_mul(MAX_SCORE as i128).is_some()`
/// Verified by the `cap_invariants` test module.
///
/// ## 3. Deployment capacity (`MAX_INVESTMENT_PER_PROJECT` vs `MAX_DEPOSIT`)
///
/// MAX_INVESTMENT_PER_PROJECT (5 M USDC) is intentionally ~200× smaller than
/// MAX_DEPOSIT (1 bn USDC). This is by design: a single large depositor should
/// not be able to direct the entire vault into one project, so the per-project
/// cap is a diversification constraint, not a throughput limit.
///
/// For the vault to be able to deploy all deposited funds, the number of active
/// projects must satisfy:
///   active_projects × MAX_INVESTMENT_PER_PROJECT ≥ total_vault_assets
///
/// At maximum vault utilisation (all depositors hit MAX_DEPOSIT with many
/// depositors), the registry must therefore list enough projects.  This is an
/// operational constraint on registry growth, not an overflow risk.
///
/// Invariant: `MAX_INVESTMENT_PER_PROJECT < MAX_DEPOSIT`
/// Invariant: `MAX_INVESTMENT_PER_PROJECT > 0`
/// Verified by the `cap_invariants` test module.

/// Minimum deposit lock duration in seconds (#33).
/// Depositors cannot withdraw within this window after their last deposit.
/// Set to 1 day (86 400 s) to prevent flash-deposit-withdraw manipulation.
const MIN_LOCK_PERIOD: u64 = 86_400;

/// Seconds in one year, used for time-weighted expected-returns (#34).
const ANNUAL_PERIOD_SECS: i128 = 31_536_000;

/// Minimum remaining TTL in ledgers before extending persistent storage rent (#388).
/// At 5 s/ledger this equals ~30 days (518 400 ledgers).
const TTL_EXTEND_THRESHOLD_LEDGERS: u32 = 518_400;

/// Target TTL in ledgers after extension (#388).
/// At 5 s/ledger this equals ~1 year (6 312 000 ledgers).
const TTL_EXTEND_TO_LEDGERS: u32 = 6_312_000;

/// Maximum duration a pause lasts before auto-expiring (#750).
/// Owner must renew to extend. 24 hours in seconds.
const PAUSE_MAX_DURATION_SECONDS: u64 = 86_400;

mod composability;
mod events;
mod logic;
mod storage;
mod types;
mod wormhole;

mod registry_interface {
    soroban_sdk::contractimport!(file = "../target/wasm32v1-none/release/project_registry.wasm");
}

pub use types::{
    CarbonCreditCalculation, ComplianceEventData, ComplianceEventPage, HBSTokenInfo, HealthStatus,
    PortfolioInfo, ProjectPosition, QueuedClaim, RegulatoryReport, ReportingSnapshotData,
    VaultError, VaultKey,
};
pub use wormhole::{BridgeDataKey, BridgeTransferPayload};

/// Wormhole core contract client interface.
/// In production, replace with `contractimport!` pointing to the
/// deployed Wormhole core contract WASM.
#[soroban_sdk::contractclient(name = "WormholeCoreClient")]
pub trait WormholeCore {
    fn verify_vaa(env: Env, vaa: Bytes) -> wormhole::ParsedVaa;
    fn publish_message(env: Env, consistency_level: u32, payload: Bytes) -> u64;
}

/// Interface that a borrower contract must implement to receive a flash loan.
///
/// When a flash loan is initiated via the vault's `flash_loan` entry point, the
/// vault transfers `amount` tokens to the receiver, then immediately invokes
/// `flash_loan_callback` on it.  The receiver is expected to use the borrowed
/// funds within that same transaction and return them together with the fee
/// before the callback returns.
///
/// # Callback contract
///
/// 1. The vault calls `flash_loan_callback` with the borrowed `amount`, the
///    `fee` that must be repaid on top, and the opaque `data` blob that the
///    original caller supplied to `flash_loan`.
/// 2. Inside the callback the receiver **must** approve and transfer
///    `amount + fee` tokens back to `vault` before returning.
/// 3. Return `true` to signal successful repayment.  Return `false` (or allow
///    the call to trap/panic) to signal failure — the vault will treat a `false`
///    return as an error and revert the entire transaction, so no tokens are
///    lost.
///
/// # Arguments
///
/// * `initiator` – the address that originally called `flash_loan`; useful for
///   access-control checks inside the receiver.
/// * `vault`     – the vault contract address; the receiver must send
///   `amount + fee` back to this address.
/// * `amount`    – the number of tokens borrowed (excluding the fee).
/// * `fee`       – the fee charged by the vault; the total repayment is
///   `amount + fee`.
/// * `data`      – arbitrary caller-supplied bytes forwarded unchanged from the
///   original `flash_loan` call; can be used to pass context to the receiver.
#[soroban_sdk::contractclient(name = "FlashLoanReceiverClient")]
pub trait FlashLoanReceiver {
    /// Execute the receiver's logic with the borrowed funds and repay the loan.
    ///
    /// Returns `true` on success (repayment transferred).  Any return value
    /// other than `true`, or a panic/trap, causes the vault to abort the
    /// flash-loan transaction.
    fn flash_loan_callback(
        env: Env,
        initiator: Address,
        vault: Address,
        amount: i128,
        fee: i128,
        data: Bytes,
    ) -> bool;
}

/// Hard cap on the management fee to protect investors (#7).
/// 500 bps = 5% maximum.
const MAX_MANAGEMENT_FEE_BPS: u32 = 500;

// ── Graduated withdrawal limits (#45) ─────────────────────────────────────────
/// Utilization tier thresholds (investments / (liquid + investments), in bps).
const UTIL_HIGH_BPS: u32 = 9_000; // 90%
const UTIL_MED_BPS: u32 = 7_000; // 70%
const UTIL_LOW_BPS: u32 = 5_000; // 50%

/// Utilization threshold above which an on-chain warning event is emitted (#45).
const UTIL_WARN_BPS: u32 = UTIL_MED_BPS;

/// Max single-withdrawal as a fraction of liquid USDC at each utilization tier.
const HIGH_TIER_PCT: i128 = 10; // 10% of liquid at ≥ 90% utilization
const MED_TIER_PCT: i128 = 25; // 25% of liquid at ≥ 70% utilization
const LOW_TIER_PCT: i128 = 50; // 50% of liquid at ≥ 50% utilization

/// Max entries accepted by `batch_deposit` in a single call, to prevent excessively
/// large transactions that could exceed Soroban ledger resource limits (#447).
const MAX_BATCH_DEPOSIT_SIZE: u32 = 20;
/// Max entries accepted by `batch_fund_projects` in a single call, for the same
/// reason as `MAX_BATCH_DEPOSIT_SIZE` (#447).
const MAX_BATCH_FUND_SIZE: u32 = 20;

pub const CONTRACT_NAME: &str = "Investment Vault";
pub const CONTRACT_DESCRIPTION: &str = "Heliobond Investment Vault";
pub const CONTRACT_VERSION: &str = "1.0.0";

/// State schema version for this contract build. Increment when a migration is required.

#[contract]
/// Build metadata per SEP-55 (#751). Enables on-chain verification that
/// a deployed WASM came from this repository's source code.
pub struct InvestmentVault;

#[contractimpl]
impl InvestmentVault {
    /// Initialise the vault.
    ///
    /// - `admin` — contract owner; may fund projects, distribute yield, set fees.
    /// - `usdc_sac` — Stellar Asset Contract address for USDC (the vault's accepted asset).
    /// - `registry` — deployed `ProjectRegistry` contract; validated immediately by calling
    ///   `total_projects()`, which panics if the address is not a valid registry.
    pub fn __constructor(env: Env, admin: Address, usdc_sac: Address, registry: Address) {
        set_owner(&env, &admin);
        // Validate that registry is a deployed ProjectRegistry contract by calling it.
        // This panics at construction time if the address is invalid.
        registry_interface::Client::new(&env, &registry).total_projects();
        // Validate that usdc_sac is a valid SAC.
        soroban_sdk::token::TokenClient::new(&env, &usdc_sac)
            .balance(&env.current_contract_address());
        env.storage()
            .instance()
            .set(&VaultKey::StateVersion, &STATE_VERSION);
        env.storage().instance().set(&VaultKey::UsdcSac, &usdc_sac);
        env.storage().instance().set(&VaultKey::Registry, &registry);
        env.storage()
            .persistent()
            .set(&VaultKey::TotalInvestments, &0i128);
        // CachedTotalAssets lives in instance storage: read on almost every call,
        // auto-bumped with the instance TTL, no separate rent needed (#85).
        env.storage()
            .instance()
            .set(&VaultKey::CachedTotalAssets, &0i128);
        Base::set_metadata(
            &env,
            7,
            String::from_str(&env, "Heliobond Shares"),
            String::from_str(&env, "HBS"),
        );
    }

    /// Return the state schema version supported by this contract build.
    pub fn state_version(_env: Env) -> u32 {
        STATE_VERSION
    }

    /// Return the version recorded in instance storage. Unversioned deployments report 0.
    pub fn stored_state_version(env: Env) -> u32 {
        read_state_version(&env)
    }

    /// Migrate older state to the current schema version.
    ///
    /// Version 0 means a deployment that predates explicit state versioning. The v1
    /// migration only records the version because existing storage layouts are unchanged.
    #[only_owner]
    pub fn migrate_state(env: Env, from_version: u32) -> u32 {
        let current = read_state_version(&env);
        if current != from_version || current > STATE_VERSION {
            panic_with_error!(&env, VaultError::UnsupportedStateVersion);
        }
        if current < STATE_VERSION {
            env.storage()
                .instance()
                .set(&VaultKey::StateVersion, &STATE_VERSION);
        }
        STATE_VERSION
    }

    /// Transfer USDC from the vault to a registered project's owner. Admin-only.
    ///
    /// Rejects funding if the project's `credit_quality` or `green_impact` is below
    /// the admin-configured minimum thresholds (see `set_funding_thresholds`; defaults
    /// are 0 so no restriction applies until explicitly configured).
    ///
    /// The insurance reserve is always protected — only `liquid_usdc - insurance_fund`
    /// is available for deployment.
    ///
    /// USDC is transferred directly to the project `owner` address registered in the
    /// `ProjectRegistry`, not to an arbitrary address.
    #[only_owner]
    pub fn fund_project(env: Env, project_id: u32, amount: i128) {
        require_not_paused(&env);
        require_multisig_disabled(&env);
        fund_project_internal(env, project_id, amount);
    }

    /// Transfer USDC from the vault to a registered project's owner with multi-sig admin approvals (#184).
    pub fn fund_project_with_approvals(
        env: Env,
        project_id: u32,
        amount: i128,
        approvals: Vec<Address>,
    ) {
        require_admin_approval(&env, approvals);
        fund_project_internal(env, project_id, amount);
    }

    /// Fund multiple projects in a single batch transaction with multi-sig approvals (#184, #188).
    ///
    /// Rejects batch requests containing duplicate project IDs to prevent double-funding.
    /// Panics with `EmptyBatchFunding` if `fundings` is empty (#445) — a no-op batch
    /// is almost certainly a caller bug and should not pay `require_admin_approval`'s
    /// cost for nothing.
    /// Panics with `BatchTooLarge` if `fundings` exceeds `MAX_BATCH_FUND_SIZE`
    /// (20 entries), preventing transactions that could exceed Soroban ledger
    /// resource limits (#447).
    pub fn batch_fund_projects(env: Env, fundings: Vec<(u32, i128)>, approvals: Vec<Address>) {
        if fundings.is_empty() {
            panic_with_error!(&env, VaultError::EmptyBatchFunding);
        }
        if fundings.len() > MAX_BATCH_FUND_SIZE {
            panic_with_error!(&env, VaultError::BatchTooLarge);
        }
        require_admin_approval(&env, approvals);
        let mut seen = Vec::new(&env);
        for funding in fundings.iter() {
            if seen.contains(funding.0) {
                panic_with_error!(&env, VaultError::DuplicateProjectId);
            }
            seen.push_back(funding.0);
            fund_project_internal(env.clone(), funding.0, funding.1);
        }
    }

    /// Return expected returns across all funded projects using a time-weighted formula (#34).
    ///
    /// For each project with an `InvestmentTimestamp` (set when first funded), returns
    /// are accrued proportionally to time elapsed since funding:
    ///   `expected += investment * score_rate * elapsed / annual_period`
    ///
    /// Projects funded before this feature was deployed fall back to the static formula
    /// (`investment * score_rate`) so no previously-funded project loses its contribution.
    pub fn get_expected_returns(env: Env) -> i128 {
        // Use cached accumulator to avoid looping through all projects (#746).
        // The accumulator is updated incrementally on fund/settle/score changes.
        // Fall back to the full loop only if the cache is uninitialized.
        let cached: Option<i128> = env
            .storage()
            .persistent()
            .get(&VaultKey::CachedExpectedReturns);
        if let Some(expected) = cached {
            return expected;
        }

        // Fallback: full computation (first call or after cache invalidation).
        let registry_addr: Address = storage::read_registry(&env);
        let registry = registry_interface::Client::new(&env, &registry_addr);
        let total_projects = registry.total_projects();
        let now = env.ledger().timestamp();

        let mut expected: i128 = 0;
        for i in 1..=total_projects {
            let investment: i128 = env
                .storage()
                .persistent()
                .get(&VaultKey::ProjectInvestment(i))
                .unwrap_or(0);
            if investment > 0 {
                let project = registry.get_project(&i);
                let score_rate = project.credit_quality as i128 + project.green_impact as i128;

                let funded_at: u64 = env
                    .storage()
                    .persistent()
                    .get(&VaultKey::InvestmentTimestamp(i))
                    .unwrap_or(0);

                if funded_at > 0 && now > funded_at {
                    // Time-weighted: accrue interest over elapsed time (#34).
                    let elapsed = (now - funded_at) as i128;
                    expected += investment * score_rate * elapsed / (200 * ANNUAL_PERIOD_SECS);
                } else {
                    // Static fallback for pre-existing investments without a timestamp.
                    expected += investment * score_rate / 200;
                }
            }
        }

        // Cache the result for subsequent calls.
        env.storage()
            .persistent()
            .set(&VaultKey::CachedExpectedReturns, &expected);
        expected
    }

    /// Return the vault's net asset value (NAV) by recomputing from on-chain
    /// state on every call (e.g., liquid USDC + investments + expected returns).
    /// #741 — Pure read: no longer writes CachedTotalAssets (that cache is
    /// updated only in mutating paths like deposit/withdraw/claim).
    pub fn total_assets(env: Env) -> i128 {
        read_total_assets(&env)
    }

    /// Convert a USDC amount to vault shares at the current NAV (ERC-4626 formula).
    /// Uses virtual shares offset to prevent donation-based share inflation (#744).
    pub fn convert_to_shares(env: Env, usdc_amount: i128) -> i128 {
        require_current_state(&env);
        let total_assets = read_total_assets(&env);
        let total_shares = Base::total_supply(&env);
        let virtual_shares = total_shares + VIRTUAL_SHARES_OFFSET;
        let virtual_assets = total_assets + VIRTUAL_SHARES_OFFSET;
        if virtual_shares == virtual_assets || virtual_shares <= 0 || virtual_assets <= 0 {
            usdc_amount
        } else {
            usdc_amount * virtual_shares / virtual_assets
        }
    }

    /// Convert vault shares to a USDC redemption value at the current NAV.
    /// Returns 0 when the vault is empty (no shares outstanding).
    pub fn convert_to_assets(env: Env, shares_amount: i128) -> i128 {
        require_current_state(&env);
        let total_assets = read_total_assets(&env);
        let total_shares = Base::total_supply(&env);
        if total_shares == 0 || total_assets == 0 {
            // No assets to redeem when vault is empty (#111)
            0
        } else {
            shares_amount * total_assets / total_shares
        }
    }

    // ── ERC-4626-style read views (#617) ─────────────────────────────────────
    //
    // All of these are pure reads: unlike `total_assets()` they never write
    // `CachedTotalAssets`, so they are safe to simulate from any client.

    /// USDC value of one whole share (10^7 base units), scaled by 10^7.
    /// Returns 10^7 (1:1) when no shares are outstanding, matching the 1:1
    /// first-deposit mint.
    pub fn share_price(env: Env) -> i128 {
        require_current_state(&env);
        let total_shares = Base::total_supply(&env);
        let total_assets = read_total_assets(&env);
        if total_shares == 0 || total_assets == 0 {
            SHARE_PRICE_SCALE
        } else {
            total_assets * SHARE_PRICE_SCALE / total_shares
        }
    }

    /// Exact number of shares `deposit(from, usdc_amount)` would mint right
    /// now, after the insurance premium and the management / volume-tier fee.
    /// Panics with the same errors `deposit` would (non-positive, below
    /// minimum, above maximum, max-transaction cap, supply cap, paused).
    pub fn preview_deposit(env: Env, usdc_amount: i128) -> i128 {
        if Self::is_deposits_paused(env.clone()) {
            panic_with_error!(&env, VaultError::Paused);
        }
        require_current_state(&env);
        validate_deposit_amount(&env, usdc_amount);
        let (_, _, investable) = deposit_breakdown(&env, usdc_amount);
        let shares = shares_for_assets(&env, investable);
        if Base::total_supply(&env) + shares > MAX_HBS_SUPPLY {
            panic_with_error!(&env, VaultError::MaxSupplyExceeded);
        }
        shares
    }

    /// What `withdraw(_, shares_amount, 0)` would do right now:
    /// `(usdc_now, usdc_queued)` — paid immediately, or burned and enqueued
    /// for `claim()` when liquid USDC is short. Exactly one of the two is
    /// non-zero. #747: when utilization exceeds the tier limit, the entire
    /// withdrawal is queued rather than rejected. The per-account deposit lock
    /// is not checked here; see `max_withdraw`.
    pub fn preview_withdraw(env: Env, shares_amount: i128) -> (i128, i128) {
        require_not_paused(&env);
        require_current_state(&env);
        if shares_amount <= 0 {
            panic_with_error!(&env, VaultError::SharesNotPositive);
        }
        if shares_amount < MIN_WITHDRAW {
            panic_with_error!(&env, VaultError::WithdrawBelowMinimum);
        }
        let usdc = assets_for_shares(&env, shares_amount);
        check_max_transaction_amount(&env, usdc);
        let liquid = liquid_usdc(&env);
        let utilization_bps = Self::get_utilization_bps(env.clone());
        let max_withdraw = withdraw_tier_limit(liquid, utilization_bps);
        if usdc > max_withdraw || usdc > liquid {
            (0, usdc)
        } else {
            (usdc, 0)
        }
    }

    /// Largest USDC amount `account` could withdraw right now: the value of
    /// its share balance, capped by the graduated utilization limit (#45)
    /// and the max-transaction cap. Returns 0 while paused, while the
    /// account's deposit lock (#33) is active, or if its balance is below
    /// the minimum withdrawal.
    pub fn max_withdraw(env: Env, account: Address) -> i128 {
        require_current_state(&env);
        if Self::is_withdrawals_paused(env.clone()) || is_deposit_locked(&env, &account) {
            return 0;
        }
        let shares = Base::balance(&env, &account);
        if shares < MIN_WITHDRAW {
            return 0;
        }
        let mut max = assets_for_shares(&env, shares);
        let limit = withdraw_tier_limit(
            claimable_liquidity(&env),
            Self::get_utilization_bps(env.clone()),
        );
        if max > limit {
            max = limit;
        }
        let tx_cap = max_transaction_amount(&env);
        if tx_cap > 0 && max > tx_cap {
            max = tx_cap;
        }
        max
    }

    /// Largest USDC amount `account` could deposit right now: `MAX_DEPOSIT`,
    /// capped by the max-transaction cap and by the remaining HBS supply
    /// headroom (#20). Returns 0 while paused. Funding rounds only block share
    /// transfers (#38), not deposits, so they don't affect this. The supply
    /// headroom is converted conservatively (using the lower of the flat and
    /// volume-tier fee), so depositing `max_deposit` never hits
    /// `MaxSupplyExceeded`.
    pub fn max_deposit(env: Env, _account: Address) -> i128 {
        require_current_state(&env);
        if Self::is_deposits_paused(env.clone()) {
            return 0;
        }
        let mut max = MAX_DEPOSIT;
        let tx_cap = max_transaction_amount(&env);
        if tx_cap > 0 && max > tx_cap {
            max = tx_cap;
        }
        let headroom_shares = MAX_HBS_SUPPLY - Base::total_supply(&env);
        if headroom_shares <= 0 {
            return 0;
        }
        let headroom_investable = assets_for_shares_or_one_to_one(&env, headroom_shares);
        let fee_bps = min_deposit_fee_bps(&env) as i128;
        let net_bps = BPS_SCALE - INSURANCE_PREMIUM_BPS - fee_bps;
        let headroom_gross = headroom_investable
            .checked_mul(BPS_SCALE)
            .map(|v| v / net_bps)
            .unwrap_or(i128::MAX);
        if max > headroom_gross {
            max = headroom_gross;
        }
        if max < MIN_DEPOSIT {
            0
        } else {
            max
        }
    }

    /// Deposit USDC and mint HBS vault shares. Returns the number of shares minted.
    ///
    /// Deductions applied before share calculation:
    /// 1. Insurance premium: `INSURANCE_PREMIUM_BPS` (50 bps = 0.5%) credited to the insurance fund.
    /// 2. Management fee: optional `ManagementFeeBps` (0–500 bps) sent to the fee recipient.
    ///
    /// The remaining investable amount is converted to shares at the current NAV.
    pub fn deposit(env: Env, from: Address, usdc_amount: i128) -> i128 {
        require_not_paused(&env);
        require_deposits_not_paused(&env);
    pub fn deposit(
        env: Env,
        from: Address,
        usdc_amount: i128,
        min_shares_out: i128,
        deadline: u64,
    ) -> i128 {
        if Self::is_deposits_paused(env.clone()) {
            panic_with_error!(&env, VaultError::Paused);
        }
        require_current_state(&env);
        from.require_auth();
        validate_deposit_amount(&env, usdc_amount);

        // Enforce deadline: reject if current ledger timestamp is past the deadline (#743).
        if deadline > 0 && env.ledger().timestamp() > deadline {
            panic_with_error!(&env, VaultError::DeadlineExpired);
        }

        // Insurance premium (#135) and management / volume-tier fee (#7, #39)
        // are deducted before share calculation. Shared with preview_deposit
        // (#617) so the preview can never drift from the real deposit.
        let (premium, fee_amount, investable) = deposit_breakdown(&env, usdc_amount);

        let shares = Self::convert_to_shares(env.clone(), investable);

        // Enforce slippage bound: reject if shares minted would be below the minimum (#743).
        if min_shares_out > 0 && shares < min_shares_out {
            panic_with_error!(&env, VaultError::SlippageLimitExceeded);
        }

        // Reject zero-share deposits to prevent rounding-based exploitation (#744).
        if shares <= 0 {
            panic_with_error!(&env, VaultError::ZeroShares);
        }

        // Enforce the max HBS supply cap before any transfers (#20).
        let total_shares = Base::total_supply(&env);
        if total_shares + shares > MAX_HBS_SUPPLY {
            panic_with_error!(&env, VaultError::MaxSupplyExceeded);
        }

        // #736 — settle the depositor's YieldDebt before minting new shares
        // so they can only claim yield accrued after this deposit, not yield
        // that was already earned by earlier holders.
        settle_yield_debt(&env, &from);

        let usdc_sac: Address = storage::read_usdc_sac(&env);
        let token = soroban_sdk::token::TokenClient::new(&env, &usdc_sac);
        token.transfer(&from, env.current_contract_address(), &usdc_amount);

        // Credit insurance fund with the premium (#135)
        let ins: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::InsuranceFund)
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&VaultKey::InsuranceFund, &(ins + premium));

        // Transfer management fee to recipient if non-zero (#7)
        if fee_amount > 0 {
            let recipient: Address = env
                .storage()
                .instance()
                .get(&VaultKey::ManagementFeeRecipient)
                .unwrap_or_else(|| panic_with_error!(&env, VaultError::FeeRecipientNotSet));
            token.transfer(&env.current_contract_address(), &recipient, &fee_amount);
        }

        // Track cumulative deposits for portfolio analytics; TTL is extended on
        // every deposit and portfolio read (#132, #388).
        let prev_dep = storage::read_total_deposited(&env, from.clone()).unwrap_or(0);
        storage::write_total_deposited(&env, from.clone(), prev_dep + usdc_amount);

        // Update cached total assets: only the investable amount stays in the
        // vault — the fee was already transferred to the fee recipient and the
        // premium is reserved for the insurance fund (#742).
        let cached_ta: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::CachedTotalAssets)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&VaultKey::CachedTotalAssets, &(cached_ta + investable));

        Base::mint(&env, &from, shares);
        lock_deposit(&env, &from);
        events::deposit(&env, &from, usdc_amount, shares);

        shares
    }

    /// Perform multiple deposits from different accounts in a single batch transaction (#184).
    ///
    /// Panics with `EmptyBatchDeposit` if `deposits` is empty (#178) — a no-op
    /// batch is almost certainly a caller bug and should not silently succeed.
    /// Panics with `BatchTooLarge` if `deposits` exceeds `MAX_BATCH_DEPOSIT_SIZE`
    /// (20 entries), preventing transactions that could exceed Soroban ledger
    /// resource limits (#447).
    pub fn batch_deposit(env: Env, deposits: Vec<(Address, i128)>) -> Vec<i128> {
        if deposits.is_empty() {
            panic_with_error!(&env, VaultError::EmptyBatchDeposit);
        }
        if deposits.len() > MAX_BATCH_DEPOSIT_SIZE {
            panic_with_error!(&env, VaultError::BatchTooLarge);
        }
        let mut minted = Vec::new(&env);
        for deposit in deposits.iter() {
            minted.push_back(Self::deposit(
                env.clone(),
                deposit.0,
                deposit.1,
                0,
                u64::MAX,
            ));
        }
        minted
    }

    /// Return the vault utilization in basis points:
    /// `total_investments * BPS_SCALE / (liquid_usdc + total_investments)`.
    /// Returns 0 when no capital is deployed. Does not call into the registry (#45).
    pub fn get_utilization_bps(env: Env) -> u32 {
        require_current_state(&env);
        let total_investments: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::TotalInvestments)
            .unwrap_or(0);
        let usdc_sac: Address = storage::read_usdc_sac(&env);
        let liquid = soroban_sdk::token::TokenClient::new(&env, &usdc_sac)
            .balance(&env.current_contract_address());
        let total_actual = liquid + total_investments;
        if total_actual == 0 {
            return 0;
        }
        (total_investments * BPS_SCALE / total_actual) as u32
    }

    /// Return a consolidated operational-status snapshot for monitoring tools (#77).
    ///
    /// Bundles state_version, is_paused, get_utilization_bps, and whether an
    /// emergency admin is configured into a single call, so monitoring/alerting
    /// integrations don't need to poll each getter separately.
    pub fn health_check(env: Env) -> HealthStatus {
        let is_paused = Self::is_paused(env.clone());
        let has_emergency_admin: bool = env
            .storage()
            .instance()
            .get::<_, Address>(&VaultKey::EmergencyAdmin)
            .is_some();

        // Check for reserve shortfall: raw USDC balance < insurance-fund reserve.
        let raw_liquid = liquid_usdc(&env);
        let insurance_reserve: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::InsuranceFund)
            .unwrap_or(0);
        let reserve_shortfall = raw_liquid < insurance_reserve;

        // True when a stale CachedExpectedReturns entry exists.
        let expected_returns_cached: bool = env
            .storage()
            .instance()
            .has(&VaultKey::CachedExpectedReturns);

        // True when a registry address has been configured.
        let registry_configured: bool = env
            .storage()
            .instance()
            .has(&VaultKey::Registry);

        HealthStatus {
            state_version: read_state_version(&env),
            is_paused,
            has_emergency_admin,
            utilization_bps: Self::get_utilization_bps(env.clone()),
            reserve_shortfall,
            expected_returns_cached,
            registry_configured,
            // Registry-specific field — not applicable to the vault.
            total_projects: 0,
        }
    }

    /// Burn `shares_amount` HBS shares and return USDC to `from`.
    ///
    /// Withdrawal is subject to graduated liquidity limits based on vault utilization
    /// (see `get_utilization_bps`). If the vault has insufficient liquid USDC to pay
    /// the full redemption, shares are burned immediately and the claim is enqueued
    /// in FIFO order — call `claim()` once liquidity is restored.
    pub fn withdraw(env: Env, from: Address, shares_amount: i128, min_usdc_return: i128) -> i128 {
        require_not_paused(&env);
        require_withdrawals_not_paused(&env);
        if Self::is_withdrawals_paused(env.clone()) {
            panic_with_error!(&env, VaultError::Paused);
        }
        require_current_state(&env);
        check_deposit_lock(&env, &from);
        // Note: from.require_auth() is called inside Base::burn
        if shares_amount <= 0 {
            panic_with_error!(&env, VaultError::SharesNotPositive);
        }
        if shares_amount < MIN_WITHDRAW {
            panic_with_error!(&env, VaultError::WithdrawBelowMinimum);
        }

        let usdc_returned = Self::convert_to_assets(env.clone(), shares_amount);
        check_max_transaction_amount(&env, usdc_returned);

        let usdc_sac = storage::read_usdc_sac(&env);
        let liquid = claimable_liquidity(&env);

        // Graduated withdrawal limit based on vault utilization (#45).
        // Protects remaining investors from bank-run scenarios when most USDC is deployed.
        let utilization_bps = Self::get_utilization_bps(env.clone());
        let max_withdraw: i128 = withdraw_tier_limit(liquid, utilization_bps);
        if utilization_bps >= UTIL_WARN_BPS {
            events::utilization_warning(&env, utilization_bps);
        }
        if usdc_returned < min_usdc_return {
            panic_with_error!(&env, VaultError::SlippageLimitExceeded);
        }

        // #747: When utilization is high and the withdrawal exceeds the tier
        // limit, queue the excess instead of reverting. The tier limit applies
        // to the immediately-paid portion; anything beyond is enqueued for
        // claim() when liquidity is restored. This makes the redemption queue
        // reachable at all utilization levels, not just below 50%.
        if usdc_returned > max_withdraw {
            // Queue the entire withdrawal: burn shares and enqueue a FIFO claim.
            Base::burn(&env, &from, shares_amount);
            let tail: u64 = env
                .storage()
                .persistent()
                .get(&VaultKey::QueueTail)
                .unwrap_or(0);
            env.storage().persistent().set(
                &VaultKey::QueueEntry(tail),
                &QueuedClaim {
                    from: from.clone(),
                    usdc_owed: usdc_returned,
                },
            );
            env.storage()
                .persistent()
                .set(&VaultKey::QueueTail, &(tail + 1));

            // Record the liability so NAV (and the share price of remaining
            // holders) is unchanged by this burn (#613).
            let liabilities = queued_liabilities(&env) + usdc_returned;
            set_queued_liabilities(&env, liabilities);
            let cached_ta: i128 = env
                .storage()
                .instance()
                .get(&VaultKey::CachedTotalAssets)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&VaultKey::CachedTotalAssets, &(cached_ta - usdc_returned));

            events::withdraw_queued(&env, &from, shares_amount, usdc_returned, liabilities);
            return 0;
        }

        if usdc_returned > liquid {
            // Insufficient liquidity: burn shares immediately (locking in the current USDC
            // value) and enqueue a FIFO claim. call claim() once liquidity is restored.
            Base::burn(&env, &from, shares_amount);
            let tail: u64 = env
                .storage()
                .persistent()
                .get(&VaultKey::QueueTail)
                .unwrap_or(0);
            env.storage().persistent().set(
                &VaultKey::QueueEntry(tail),
                &QueuedClaim {
                    from: from.clone(),
                    usdc_owed: usdc_returned,
                },
            );
            env.storage()
                .persistent()
                .set(&VaultKey::QueueTail, &(tail + 1));

            // Record the liability so NAV (and the share price of remaining
            // holders) is unchanged by this burn (#613).
            let liabilities = queued_liabilities(&env) + usdc_returned;
            set_queued_liabilities(&env, liabilities);
            let cached_ta: i128 = env
                .storage()
                .instance()
                .get(&VaultKey::CachedTotalAssets)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&VaultKey::CachedTotalAssets, &(cached_ta - usdc_returned));

            events::withdraw_queued(&env, &from, shares_amount, usdc_returned, liabilities);
            return 0;
        }

        Base::burn(&env, &from, shares_amount);

        // Update cached total assets: liquid decreases by usdc_returned (#81, #85)
        let cached_ta: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::CachedTotalAssets)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&VaultKey::CachedTotalAssets, &(cached_ta - usdc_returned));

        soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
            &env.current_contract_address(),
            &from,
            &usdc_returned,
        );

        events::withdraw(&env, &from, shares_amount, usdc_returned);
        usdc_returned
    }

    /// Settle queued redemptions in FIFO order using available liquid USDC (#3).
    ///
    /// Stops at the head entry if it cannot be fully satisfied — available liquidity
    /// is NOT used to pay out later, smaller entries. This preserves strict ordering
    /// so no claimant can be skipped ahead of an earlier one.
    ///
    /// Anyone may call this function; no auth required.
    pub fn claim(env: Env) -> i128 {
        require_current_state(&env);
        let head: u64 = env
            .storage()
            .persistent()
            .get(&VaultKey::QueueHead)
            .unwrap_or(0);
        let tail: u64 = env
            .storage()
            .persistent()
            .get(&VaultKey::QueueTail)
            .unwrap_or(0);

        if head == tail {
            return 0; // queue is empty
        }

        let usdc_sac: Address = storage::read_usdc_sac(&env);
        // Use claimable_liquidity to reserve insurance fund and outstanding
        // yield from the settlement pool (#762).
        let mut liquid = claimable_liquidity(&env);
        let mut total_paid: i128 = 0;
        let mut idx = head;

        while idx < tail && liquid > 0 {
            let entry: QueuedClaim = env
                .storage()
                .persistent()
                .get(&VaultKey::QueueEntry(idx))
                .unwrap_or_else(|| panic_with_error!(&env, VaultError::QueueEntryMissing));

            if entry.usdc_owed > liquid {
                break; // can't fully satisfy this entry yet; preserve FIFO order
            }

            // CEI: remove from storage before the external transfer
            env.storage()
                .persistent()
                .remove(&VaultKey::QueueEntry(idx));
            liquid -= entry.usdc_owed;
            total_paid += entry.usdc_owed;
            idx += 1;
            let current_liabilities = queued_liabilities(&env);
            if current_liabilities < entry.usdc_owed {
                panic_with_error!(&env, VaultError::LiabilitiesUnderflow);
            }
            let liabilities = current_liabilities - entry.usdc_owed;
            set_queued_liabilities(&env, liabilities);

            soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
                &env.current_contract_address(),
                &entry.from,
                &entry.usdc_owed,
            );
            events::withdraw_claimed(&env, &entry.from, entry.usdc_owed, idx - 1, liabilities);
        }

        if idx != head {
            env.storage().persistent().set(&VaultKey::QueueHead, &idx);
        }

        // CachedTotalAssets is unchanged: liquid USDC and QueuedLiabilities
        // both fell by total_paid, so NAV is the same (#613). The liability was
        // already deducted from NAV when each entry was enqueued.

        total_paid
    }

    // ── Yield distribution (#125) ──────────────────────────────────────────────

    /// Deposit USDC yield into the vault and update the per-share accumulator.
    /// Called by the owner when a project makes a repayment.
    #[only_owner]
    pub fn receive_yield(env: Env, from: Address, amount: i128) {
        require_multisig_disabled(&env);
        receive_yield_internal(env, from, amount);
    }

    /// Deposit USDC yield into the vault using multi-sig admin approvals (#184, #436).
    ///
    /// Mirrors `fund_project_with_approvals`/`claim_insurance_with_approvals`: this is
    /// the only usable path into `receive_yield_internal` once multisig is enabled,
    /// since `receive_yield` itself is permanently blocked by `require_multisig_disabled`
    /// after `set_multisig_admin` sets a threshold > 0.
    pub fn receive_yield_with_approvals(
        env: Env,
        from: Address,
        amount: i128,
        approvals: Vec<Address>,
    ) {
        require_admin_approval(&env, approvals);
        receive_yield_internal(env, from, amount);
    }

    /// Return the USDC yield claimable by `account` without modifying state.
    pub fn claimable_yield(env: Env, account: Address) -> i128 {
        require_current_state(&env);
        let accum: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldPerShareAccum)
            .unwrap_or(0);
        let debt: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldDebt(account.clone()))
            .unwrap_or(0);
        let shares = Base::balance(&env, &account);
        shares * (accum - debt) / YIELD_SCALE
    }

    /// Claim accumulated yield for `from`. Transfers claimable USDC to `from`.
    pub fn claim_yield(env: Env, from: Address) -> i128 {
        require_current_state(&env);
        from.require_auth();
        let accum: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldPerShareAccum)
            .unwrap_or(0);
        let debt: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldDebt(from.clone()))
            .unwrap_or(0);
        let shares = Base::balance(&env, &from);
        let claimable = shares * (accum - debt) / YIELD_SCALE;

        if claimable <= 0 {
            return 0;
        }

        // Update debt checkpoint before transfer (CEI)
        env.storage()
            .persistent()
            .set(&VaultKey::YieldDebt(from.clone()), &accum);

        let usdc_sac: Address = storage::read_usdc_sac(&env);
        let liquid = soroban_sdk::token::TokenClient::new(&env, &usdc_sac)
            .balance(&env.current_contract_address());
        if claimable > liquid {
            panic_with_error!(&env, VaultError::InsufficientLiquidYield);
        }

        soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
            &env.current_contract_address(),
            &from,
            &claimable,
        );

        // Update cached total assets: liquid decreases by claimable (#81, #85)
        let cached_ta: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::CachedTotalAssets)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&VaultKey::CachedTotalAssets, &(cached_ta - claimable));

        // #738 — decrease unclaimed yield so total_assets stays correct
        let unclaimed: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::UnclaimedYield)
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&VaultKey::UnclaimedYield, &(unclaimed - claimable));

        events::yield_claimed(&env, &from, claimable);
        claimable
    }

    // ── Portfolio analytics (#132) ─────────────────────────────────────────────

    /// Return a full on-chain portfolio snapshot for `account`.
    pub fn get_portfolio(env: Env, account: Address) -> PortfolioInfo {
        require_current_state(&env);
        let shares = Base::balance(&env, &account);
        let total_shares = Base::total_supply(&env);
        let usdc_value = Self::convert_to_assets(env.clone(), shares);

        let accum: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldPerShareAccum)
            .unwrap_or(0);
        let debt: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::YieldDebt(account.clone()))
            .unwrap_or(0);
        let claimable_yield = shares * (accum - debt) / YIELD_SCALE;

        let share_of_pool_bps = if total_shares == 0 {
            0
        } else {
            shares * BPS_SCALE / total_shares
        };

        let total_deposited = storage::read_total_deposited(&env, account.clone()).unwrap_or(0);

        PortfolioInfo {
            shares,
            usdc_value,
            claimable_yield,
            share_of_pool_bps,
            total_deposited,
        }
    }

    // ── Insurance fund (#135) ──────────────────────────────────────────────────

    /// Return the current insurance fund USDC balance.
    pub fn insurance_fund_balance(env: Env) -> i128 {
        require_current_state(&env);
        env.storage()
            .persistent()
            .get(&VaultKey::InsuranceFund)
            .unwrap_or(0)
    }

    /// Pay out an insurance claim for a defaulted project (owner only).
    /// Transfers `amount` from the insurance fund to `recipient`.
    ///
    /// The project must be settled with a non-zero impairment, and `amount`
    /// is capped at that impairment (#700).
    #[only_owner]
    pub fn claim_insurance(env: Env, project_id: u32, recipient: Address, amount: i128) {
        require_multisig_disabled(&env);
        claim_insurance_internal(env, project_id, recipient, amount);
    }

    /// Pay out an insurance claim for a defaulted project using multi-sig approvals (#184).
    pub fn claim_insurance_with_approvals(
        env: Env,
        project_id: u32,
        recipient: Address,
        amount: i128,
        approvals: Vec<Address>,
    ) {
        require_admin_approval(&env, approvals);
        claim_insurance_internal(env, project_id, recipient, amount);
    }

    /// Configure multi-sig admin signers and approval threshold (owner-only) (#184).
    #[only_owner]
    pub fn set_multisig_admin(env: Env, signers: Vec<Address>, threshold: u32) {
        require_not_paused(&env);
        validate_multisig_config(&env, &signers, threshold);
        env.storage()
            .instance()
            .set(&VaultKey::MultiSigSigners, &signers);
        env.storage()
            .instance()
            .set(&VaultKey::MultiSigThreshold, &threshold);
    }

    /// Return the list of multi-sig admin signers and required threshold (#184).
    pub fn get_multisig_admin(env: Env) -> (Vec<Address>, u32) {
        let signers = env
            .storage()
            .instance()
            .get(&VaultKey::MultiSigSigners)
            .unwrap_or_else(|| Vec::new(&env));
        let threshold = env
            .storage()
            .instance()
            .get(&VaultKey::MultiSigThreshold)
            .unwrap_or(0);
        (signers, threshold)
    }

    // ── Multi-asset configuration (#133) ──────────────────────────────────────

    /// Return the primary accepted asset (USDC SAC address).
    /// Multi-asset vaults should extend this by adding accepted_assets to config.
    pub fn accepted_asset(env: Env) -> Address {
        require_current_state(&env);
        storage::read_usdc_sac(&env)
    }

    // ── Management fee (#7) ───────────────────────────────────────────────────

    /// Set the optional management fee deducted from each deposit.
    /// `fee_bps` is bounded by MAX_MANAGEMENT_FEE_BPS (500 = 5%).
    /// Pass `fee_bps = 0` to disable the fee entirely.
    #[only_owner]
    pub fn set_management_fee(env: Env, fee_bps: u32, recipient: Address) {
        require_not_paused(&env);
        require_current_state(&env);
        if fee_bps > MAX_MANAGEMENT_FEE_BPS {
            panic_with_error!(&env, VaultError::FeeExceedsMaximum);
        }
        let current_fee: u32 = env
            .storage()
            .instance()
            .get(&VaultKey::ManagementFeeBps)
            .unwrap_or(0);
        let current_recipient: Option<Address> = env
            .storage()
            .instance()
            .get(&VaultKey::ManagementFeeRecipient);
        if current_fee == fee_bps && current_recipient == Some(recipient.clone()) {
            return;
        }
        // Re-validate the volume-discount tier: if the management fee was
        // lowered below the active tier's discounted rate, remove the tier
        // so it cannot charge more than the base fee (#717).
        let tier_bps: u32 = env
            .storage()
            .instance()
            .get(&VaultKey::VolumeTierFeeBps)
            .unwrap_or(0);
        if tier_bps > 0 && tier_bps > fee_bps {
            env.storage()
                .instance()
                .remove(&VaultKey::VolumeTierThreshold);
            env.storage().instance().remove(&VaultKey::VolumeTierFeeBps);
        }

        env.storage()
            .instance()
            .set(&VaultKey::ManagementFeeBps, &fee_bps);
        env.storage()
            .instance()
            .set(&VaultKey::ManagementFeeRecipient, &recipient);
        events::management_fee_set(&env, &recipient, fee_bps);
    }

    /// Return the current management fee in basis points (0 = disabled).
    pub fn get_management_fee_bps(env: Env) -> u32 {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::ManagementFeeBps)
            .unwrap_or(0)
    }

    // ── Secondary market trading (#126) ──────────────────────────────────────

    /// Enable secondary market trading for HBS shares. Admin-only.
    /// Once enabled, the flag is readable by external DEX integrations via
    /// `is_trading_enabled`. HBS is natively SEP-41 tradeable on Stellar DEX;
    /// this flag signals to UIs and aggregators that the token is officially listed.
    #[only_owner]
    pub fn enable_secondary_trading(env: Env) {
        require_current_state(&env);
        let enabled: bool = env
            .storage()
            .instance()
            .get(&VaultKey::TradingEnabled)
            .unwrap_or(false);
        if enabled {
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::TradingEnabled, &true);
        events::trading_enabled(&env, true);
    }

    /// Return whether the admin has enabled secondary market trading for HBS.
    pub fn is_trading_enabled(env: Env) -> bool {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::TradingEnabled)
            .unwrap_or(false)
    }

    // ── Minimum funding thresholds (#47) ──────────────────────────────────────

    /// Set the minimum score thresholds a project must meet before it can be funded.
    ///
    /// Both values must be 0–100. The default is 0 (no restriction), which preserves
    /// backwards compatibility until the admin explicitly raises the bar.
    /// Emits `FundingThresholdsSet`. Admin-only.
    #[only_owner]
    pub fn set_funding_thresholds(env: Env, min_credit_quality: u32, min_green_impact: u32) {
        require_not_paused(&env);
        require_current_state(&env);
        if min_credit_quality > MAX_SCORE || min_green_impact > MAX_SCORE {
            panic_with_error!(&env, VaultError::ThresholdOutOfRange);
        }
        env.storage()
            .instance()
            .set(&VaultKey::MinCreditQuality, &min_credit_quality);
        env.storage()
            .instance()
            .set(&VaultKey::MinGreenImpact, &min_green_impact);
        events::funding_thresholds_set(&env, min_credit_quality, min_green_impact);
    }

    /// Return the minimum credit quality threshold (0–100). Default is 0 (no restriction).
    pub fn get_min_credit_quality(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&VaultKey::MinCreditQuality)
            .unwrap_or(0)
    }

    /// Return the minimum green impact threshold (0–100). Default is 0 (no restriction).
    pub fn get_min_green_impact(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&VaultKey::MinGreenImpact)
            .unwrap_or(0)
    }

    // ── Dependency injection (#76) ─────────────────────────────────────────────

    /// Replace the ProjectRegistry dependency. Admin-only (#76).
    ///
    /// The new address is validated immediately by calling `total_projects()` on it —
    /// panics if the address is not a deployed ProjectRegistry.
    ///
    /// **Security:** This is a high-privilege operation. The admin key is the only
    /// protection against swapping in a malicious registry. Treat the admin key as a
    /// security boundary (ideally a multisig account).
    ///
    /// Emits `RegistryChanged`.
    #[only_owner]
    pub fn set_registry(env: Env, new_registry: Address) {
        require_not_paused(&env);
        require_current_state(&env);
        // Validate that the new address is a deployed ProjectRegistry by calling it.
        // Panics at call time if the address is not a valid registry contract.
        registry_interface::Client::new(&env, &new_registry).total_projects();
        let old: Address = storage::read_registry(&env);
        env.storage()
            .instance()
            .set(&VaultKey::Registry, &new_registry);
        events::registry_changed(&env, &old, &new_registry);
    }

    /// Return the current ProjectRegistry contract address.
    pub fn get_registry(env: Env) -> Address {
        require_current_state(&env);
        storage::read_registry(&env)
    }

    /// Return HBS token metadata for DEX listing and secondary market integration.
    /// The `trading_enabled` field mirrors `is_trading_enabled()`.
    pub fn get_hbs_token_info(env: Env) -> HBSTokenInfo {
        require_current_state(&env);
        let trading_enabled: bool = env
            .storage()
            .instance()
            .get(&VaultKey::TradingEnabled)
            .unwrap_or(false);
        HBSTokenInfo {
            name: String::from_str(&env, "Heliobond Shares"),
            symbol: String::from_str(&env, "HBS"),
            decimals: 7,
            trading_enabled,
        }
    }

    /// Return the maximum total HBS share supply this contract build will ever mint (#20).
    pub fn max_hbs_supply(_env: Env) -> i128 {
        MAX_HBS_SUPPLY
    }

    /// Return the total USDC amount currently invested in `project_id` from this vault.
    pub fn get_project_investment(env: Env, project_id: u32) -> i128 {
        require_current_state(&env);
        env.storage()
            .persistent()
            .get(&VaultKey::ProjectInvestment(project_id))
            .unwrap_or(0)
    }

    /// Return principal from a project to the vault (#631).
    ///
    /// Transfers `amount` USDC from `from` into the vault and applies it
    /// against the project's outstanding investment. Anything above the
    /// outstanding balance stays in the vault as liquid USDC (a gain for
    /// shareholders) rather than going negative. NAV is unchanged by the
    /// principal part: liquid USDC rises by exactly what investments fall.
    /// Panics with `AmountNotPositive`, or `ProjectAlreadySettled` once
    /// `settle_project` has run. Emits `PrincipalRepaid`.
    pub fn repay_principal(env: Env, from: Address, project_id: u32, amount: i128) {
        require_not_paused(&env);
        require_current_state(&env);
        from.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        require_not_settled(&env, project_id);

        let outstanding = read_i128(&env, &VaultKey::ProjectInvestment(project_id));
        if outstanding <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }

        let applied = amount.min(outstanding);
        let usdc_sac: Address = storage::read_usdc_sac(&env);
        let token_client = soroban_sdk::token::TokenClient::new(&env, &usdc_sac);

        // Transfer only the amount that will be applied, not the full amount.
        // This prevents over-payments from staying in the vault as unaccounted liquid USDC (#765).
        token_client.transfer(&from, env.current_contract_address(), &applied);

        // Refund any excess if the payer sent more than outstanding
        if amount > applied {
            let excess = amount - applied;
            token_client.transfer(&env.current_contract_address(), &from, &excess);
        }

        if applied > 0 {
            reduce_outstanding(&env, project_id, applied);
            let repaid = read_i128(&env, &VaultKey::ProjectRepaid(project_id));
            env.storage()
                .persistent()
                .set(&VaultKey::ProjectRepaid(project_id), &(repaid + applied));
        }
        events::principal_repaid(&env, project_id, &from, applied, outstanding - applied);
    }

    /// Close a matured project's books (#631). Owner-only.
    ///
    /// Requires the registry to report the project as mature. Any principal
    /// still outstanding is written off as impairment (removed from
    /// `TotalInvestments`, so NAV reflects the loss), and the project is
    /// marked settled: further `fund_project` / `repay_principal` calls for
    /// it panic with `ProjectAlreadySettled`. Emits `ProjectSettled`.
    ///
    /// The registry status is not changed here; the registry owner moves it
    /// to `Completed` with `set_project_status` once settlement is final.
    #[only_owner]
    pub fn settle_project(env: Env, project_id: u32) {
        require_not_paused(&env);
        require_current_state(&env);
        require_not_settled(&env, project_id);

        let registry_addr: Address = storage::read_registry(&env);
        if !registry_interface::Client::new(&env, &registry_addr).is_mature(&project_id) {
            panic_with_error!(&env, VaultError::ProjectNotMature);
        }

        let impairment = read_i128(&env, &VaultKey::ProjectInvestment(project_id));
        if impairment > 0 {
            reduce_outstanding(&env, project_id, impairment);
            env.storage()
                .persistent()
                .set(&VaultKey::ProjectImpairment(project_id), &impairment);
        }
        env.storage()
            .persistent()
            .set(&VaultKey::ProjectSettled(project_id), &true);

        // Invalidate the cached expected-returns so the next call recomputes
        // from the updated TotalInvestments (settlement writes off impairment).
        env.storage()
            .persistent()
            .remove(&VaultKey::CachedExpectedReturns);

        let repaid = read_i128(&env, &VaultKey::ProjectRepaid(project_id));
        events::project_settled(&env, project_id, repaid + impairment, repaid, impairment);
    }

    /// Return the vault-side lifecycle position of `project_id` (#631):
    /// funded, repaid, outstanding and impaired principal, plus maturity and
    /// settlement flags, for the frontend's project page.
    pub fn get_project_position(env: Env, project_id: u32) -> ProjectPosition {
        let outstanding = read_i128(&env, &VaultKey::ProjectInvestment(project_id));
        let repaid = read_i128(&env, &VaultKey::ProjectRepaid(project_id));
        let impairment = read_i128(&env, &VaultKey::ProjectImpairment(project_id));
        let registry_addr: Address = storage::read_registry(&env);
        let mature = registry_interface::Client::new(&env, &registry_addr).is_mature(&project_id);
        ProjectPosition {
            funded: outstanding + repaid + impairment,
            repaid,
            outstanding,
            impairment,
            mature,
            settled: is_settled(&env, project_id),
        }
    }

    /// Return USDC investment amounts for a list of project IDs in one call (#35).
    ///
    /// Results are returned in the same order as `project_ids`. Unknown or
    /// unfunded projects return 0. Callers can map over the registry's
    /// `total_projects()` count and call this once instead of issuing one
    /// cross-contract call per project.
    pub fn get_project_investments_batch(env: Env, project_ids: Vec<u32>) -> Vec<i128> {
        require_current_state(&env);
        let mut results = Vec::new(&env);
        for id in project_ids.iter() {
            let amount: i128 = env
                .storage()
                .persistent()
                .get(&VaultKey::ProjectInvestment(id))
                .unwrap_or(0);
            results.push_back(amount);
        }
        results
    }

    /// Return USDC investment amounts for all projects 1..=`total_projects` (#35).
    ///
    /// Each tuple is `(project_id, invested_usdc)`. Projects with no recorded
    /// investment are included with a value of 0 so the caller can always
    /// correlate by position.
    pub fn get_all_project_investments(env: Env) -> Vec<(u32, i128)> {
        require_current_state(&env);
        let registry_addr: Address = storage::read_registry(&env);
        let total = registry_interface::Client::new(&env, &registry_addr).total_projects();
        let mut results = Vec::new(&env);
        for id in 1..=total {
            let amount: i128 = env
                .storage()
                .persistent()
                .get(&VaultKey::ProjectInvestment(id))
                .unwrap_or(0);
            results.push_back((id, amount));
        }
        results
    }

    // ── Withdrawal sliding window (#36) ───────────────────────────────────────

    /// Configure the minimum number of ledgers that must pass after a deposit
    /// before the same address may withdraw (#36).
    ///
    /// `ledgers = 1` (the default) retains the existing behaviour: a deposit and
    /// a withdrawal cannot appear in the same ledger. Larger values enforce a
    /// longer cooldown — e.g., `ledgers = 720` (≈1 hour at 5 s/ledger) prevents
    /// instant-exit strategies in volatile markets.
    /// `ledgers = 0` disables the window entirely (not recommended).
    #[only_owner]
    pub fn set_withdrawal_window(env: Env, ledgers: u32) {
        require_not_paused(&env);
        require_current_state(&env);
        env.storage()
            .instance()
            .set(&VaultKey::WithdrawalWindowLedgers, &ledgers);
        events::withdrawal_window_set(&env, ledgers);
    }

    /// Return the currently configured withdrawal window in ledgers (#36).
    /// Returns 1 when no explicit window has been set (same-ledger protection).
    pub fn get_withdrawal_window(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&VaultKey::WithdrawalWindowLedgers)
            .unwrap_or(1)
    }

    // ── Dynamic fee structure (#39) ───────────────────────────────────────────

    /// Configure a two-tier volume-discount fee schedule for deposits (#39).
    ///
    /// When a deposit amount meets or exceeds `threshold`, the effective management
    /// fee rate is `discounted_bps` instead of the flat `ManagementFeeBps`. Pass
    /// `threshold = 0` to disable the tier (reverts to flat rate for all deposits).
    ///
    /// Constraints:
    /// - `discounted_bps` must not exceed the current `ManagementFeeBps` (discounts only).
    /// - `discounted_bps` must not exceed `MAX_MANAGEMENT_FEE_BPS`.
    ///
    /// Admin-only.
    #[only_owner]
    pub fn set_volume_fee_tier(env: Env, threshold: i128, discounted_bps: u32) {
        require_not_paused(&env);
        require_current_state(&env);
        if discounted_bps > MAX_MANAGEMENT_FEE_BPS {
            panic_with_error!(&env, VaultError::FeeExceedsMaximum);
        }
        if threshold < 0 {
            panic_with_error!(&env, VaultError::NegativeMaxTransactionAmount);
        }
        // The discounted rate must not exceed the *current* management fee,
        // not just the absolute cap — otherwise a "discount" tier can charge
        // more than the base fee (#717).
        let current_fee: u32 = env
            .storage()
            .instance()
            .get(&VaultKey::ManagementFeeBps)
            .unwrap_or(0);
        if discounted_bps > current_fee {
            panic_with_error!(&env, VaultError::FeeExceedsMaximum);
        }
        if threshold == 0 {
            // Disable the tier entirely.
            env.storage()
                .instance()
                .remove(&VaultKey::VolumeTierThreshold);
            env.storage().instance().remove(&VaultKey::VolumeTierFeeBps);
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::VolumeTierThreshold, &threshold);
        env.storage()
            .instance()
            .set(&VaultKey::VolumeTierFeeBps, &discounted_bps);
    }

    /// Return the configured volume-discount tier as `(threshold, discounted_bps)`.
    /// Returns `(0, 0)` when no tier is active.
    pub fn get_volume_fee_tier(env: Env) -> (i128, u32) {
        require_current_state(&env);
        let threshold: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::VolumeTierThreshold)
            .unwrap_or(0);
        let bps: u32 = env
            .storage()
            .instance()
            .get(&VaultKey::VolumeTierFeeBps)
            .unwrap_or(0);
        (threshold, bps)
    }

    // ── Per-project investment cap (#32) ──────────────────────────────────────

    /// Set the maximum total USDC the vault may invest in any single project. Admin-only.
    ///
    /// Defaults to `MAX_INVESTMENT_PER_PROJECT` (5 M USDC) until explicitly changed.
    /// Pass 0 to restore the compile-time default.
    #[only_owner]
    pub fn set_max_investment_per_project(env: Env, cap: i128) {
        require_not_paused(&env);
        require_current_state(&env);
        if cap < 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        let stored_cap = if cap == 0 {
            MAX_INVESTMENT_PER_PROJECT
        } else {
            cap
        };
        env.storage()
            .instance()
            .set(&VaultKey::MaxInvestmentPerProject, &stored_cap);
        events::investment_cap_set(&env, stored_cap);
    }

    /// Return the remaining USDC capacity that may still be invested in `project_id`.
    ///
    /// A return value of 0 means the cap is already reached; further funding calls will
    /// fail with `InvestmentCapExceeded`.
    pub fn investment_capacity(env: Env, project_id: u32) -> i128 {
        require_current_state(&env);
        let cap: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::MaxInvestmentPerProject)
            .unwrap_or(MAX_INVESTMENT_PER_PROJECT);
        let invested: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::ProjectInvestment(project_id))
            .unwrap_or(0);
        let remaining = cap - invested;
        if remaining < 0 {
            0
        } else {
            remaining
        }
    }

    // ── Deposit lock-up expiry query (#33) ────────────────────────────────────

    /// Return the Unix timestamp (seconds) at which `account`'s deposit lock expires.
    ///
    /// Returns 0 if `account` has never deposited, meaning no lock is in force.
    /// If the returned timestamp is in the future, `withdraw` will reject the call
    /// with `DepositLocked`.
    pub fn get_deposit_lock_expiry(env: Env, account: Address) -> u64 {
        let deposited_at: u64 = env
            .storage()
            .persistent()
            .get(&VaultKey::LastDeposit(account))
            .unwrap_or(0);
        if deposited_at == 0 {
            0
        } else {
            deposited_at + MIN_LOCK_PERIOD
        }
    }

    // ── Bridge ────────────────────────────────────────────────────────────────

    /// Set the cross-chain bridge contract address (owner-only) (#184).
    #[only_owner]
    pub fn set_bridge(env: Env, bridge: Address) {
        require_not_paused(&env);
        require_current_state(&env);
        let current: Option<Address> = env.storage().instance().get(&VaultKey::Bridge);
        if current == Some(bridge.clone()) {
            return;
        }
        env.storage().instance().set(&VaultKey::Bridge, &bridge);
        events::bridge_set(&env, &bridge);
    }

    /// Mint HBS shares resulting from an authorized cross-chain bridge transfer (#184).
    pub fn bridge_mint(env: Env, to: Address, amount: i128) {
        require_current_state(&env);
        let bridge: Address = env
            .storage()
            .instance()
            .get(&VaultKey::Bridge)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::BridgeNotSet));
        bridge.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        // #1102 — per-transaction bridge mint cap (0 means uncapped).
        let cap: i128 = env
            .storage()
            .instance()
            .get(&VaultKey::MaxBridgeMintAmount)
            .unwrap_or(0);
        if cap > 0 && amount > cap {
            panic_with_error!(&env, VaultError::BridgeMintExceedsLimit);
        }
        if Base::total_supply(&env) + amount > MAX_HBS_SUPPLY {
            panic_with_error!(&env, VaultError::MaxSupplyExceeded);
        }
        // #736 — settle YieldDebt before minting bridge shares
        settle_yield_debt(&env, &to);
        Base::mint(&env, &to, amount);
        lock_deposit(&env, &to);
        events::bridge_mint(&env, &to, amount);
    }

    /// Burn HBS shares to initiate an outbound cross-chain bridge transfer (#184).
    pub fn bridge_burn(env: Env, from: Address, amount: i128) {
        require_current_state(&env);
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        Base::burn(&env, &from, amount);
        events::bridge_burn(&env, &from, amount);
    }

    /// Set the per-transaction HBS mint cap for bridge operations (owner-only) (#1102).
    ///
    /// Pass 0 to remove the cap. Any positive value limits each `bridge_mint`
    /// call to at most `amount` HBS shares; a compromised bridge contract can
    /// then mint no more than this amount per transaction.
    #[only_owner]
    pub fn set_max_bridge_mint_amount(env: Env, amount: i128) {
        require_not_paused(&env);
        require_current_state(&env);
        if amount < 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        env.storage()
            .instance()
            .set(&VaultKey::MaxBridgeMintAmount, &amount);
        events::max_bridge_mint_amount_set(&env, amount);
    }

    /// Return the current per-transaction bridge mint cap (0 = no limit) (#1102).
    pub fn max_bridge_mint_amount(env: Env) -> i128 {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::MaxBridgeMintAmount)
            .unwrap_or(0)
    }

    // ── Wormhole bridge ────────────────────────────────────────────────────────

    /// Set the Wormhole core contract address (owner-only) (#184).
    #[only_owner]
    pub fn set_wormhole_core(env: Env, core: Address) {
        require_not_paused(&env);
        require_current_state(&env);
        env.storage()
            .instance()
            .set(&BridgeDataKey::WormholeCore, &core);
    }

    /// Mark (or unmark) a `(chain_id, emitter_address)` pair as a trusted
    /// Wormhole message emitter. `complete_bridge_transfer` rejects any VAA
    /// whose emitter isn't marked trusted here (#267).
    #[only_owner]
    pub fn set_trusted_emitter(
        env: Env,
        chain_id: u32,
        emitter_address: BytesN<32>,
        trusted: bool,
    ) {
        require_not_paused(&env);
        require_current_state(&env);
        env.storage().persistent().set(
            &BridgeDataKey::TrustedEmitter(chain_id, emitter_address.clone()),
            &trusted,
        );
        events::trusted_emitter_set(&env, chain_id, &emitter_address, trusted);
    }

    /// Initiate an outbound Wormhole cross-chain bridge transfer of HBS shares (#184).
    pub fn initiate_bridge_transfer(
        env: Env,
        from: Address,
        amount: i128,
        target_chain: u32,
        recipient: BytesN<32>,
        recipient_kind: u32,
        nonce: u64,
    ) -> u64 {
        require_current_state(&env);
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        // Reject targets no guardian will relay to before burning, otherwise
        // the shares are destroyed with no inbound mint ever arriving (#568).
        if target_chain == 0 || target_chain == wormhole::chain_id::STELLAR {
            panic_with_error!(&env, VaultError::BridgeWrongTargetChain);
        }
        Base::burn(&env, &from, amount);

        let token_address = wormhole::address_to_bytes32(&env, &env.current_contract_address());
        let payload = wormhole::BridgeTransferPayload {
            token_address,
            recipient: recipient.clone(),
            recipient_kind,
            amount,
            source_chain: wormhole::chain_id::STELLAR,
            target_chain,
            nonce,
        };
        let payload_bytes = wormhole::serialize_bridge_payload(&env, &payload);
        let core: Address = env
            .storage()
            .instance()
            .get(&BridgeDataKey::WormholeCore)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::WormholeCoreNotSet));
        let client = WormholeCoreClient::new(&env, &core);
        let sequence = client.publish_message(&0u32, &payload_bytes);
        events::bridge_transfer_initiated(&env, &from, amount, target_chain, &recipient, sequence);
        sequence
    }

    /// Complete an inbound Wormhole cross-chain bridge transfer using a verified VAA (#184).
    pub fn complete_bridge_transfer(env: Env, vaa: Bytes) {
        require_current_state(&env);
        let core: Address = env
            .storage()
            .instance()
            .get(&BridgeDataKey::WormholeCore)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::WormholeCoreNotSet));
        let client = WormholeCoreClient::new(&env, &core);
        let parsed = client.verify_vaa(&vaa);
        let transfer = wormhole::parse_bridge_payload(&env, &parsed.payload);

        // Reject non-positive amounts before minting (#760).
        if transfer.amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }

        // Trust decision keyed off the VAA envelope's guardian-verified origin
        // chain, not the payload-embedded (unverified) transfer.source_chain (#452).
        let trusted: bool = env
            .storage()
            .persistent()
            .get(&BridgeDataKey::TrustedEmitter(
                parsed.emitter_chain,
                parsed.emitter_address.clone(),
            ))
            .unwrap_or(false);
        if !trusted {
            panic_with_error!(&env, VaultError::EmitterNotTrusted);
        }
        // The payload's target_chain is decoded and is now checked (#454) rather
        // than silently ignored — the field exists specifically to prevent a
        // message meant for a different destination from being processed here.
        if transfer.target_chain != wormhole::chain_id::STELLAR {
            panic_with_error!(&env, VaultError::BridgeWrongTargetChain);
        }
        // The payload's token_address is decoded and is now checked (#453) rather
        // than silently ignored — otherwise a VAA about a different asset would
        // be accepted and minted as HBS anyway if the emitter is ever reused for
        // a multi-asset bridge.
        if transfer.token_address
            != wormhole::address_to_bytes32(&env, &env.current_contract_address())
        {
            panic_with_error!(&env, VaultError::BridgeTokenMismatch);
        }
        // Replay protection: key on the payload body hash (and emitter identity),
        // not the full VAA bytes — a re-signed copy of the same message with a
        // different guardian signature subset produces different VAA bytes but
        // the same body, so hashing the body catches replays (#759).
        let digest: BytesN<32> = env.crypto().sha256(&parsed.payload).into();
        let replay_key = BridgeDataKey::ConsumedVaa(digest.clone());
        if env.storage().persistent().has(&replay_key) {
            panic_with_error!(&env, VaultError::VaaAlreadyConsumed);
        }
        env.storage().persistent().set(&replay_key, &true);

        let to = wormhole::bytes32_to_address(&env, &transfer.recipient, transfer.recipient_kind);
        if Base::total_supply(&env) + transfer.amount > MAX_HBS_SUPPLY {
            panic_with_error!(&env, VaultError::MaxSupplyExceeded);
        }
        // #736 — settle YieldDebt before minting bridge shares
        settle_yield_debt(&env, &to);
        Base::mint(&env, &to, transfer.amount);
        lock_deposit(&env, &to);
        events::bridge_transfer_completed(
            &env,
            parsed.emitter_chain,
            &parsed.emitter_address,
            &to,
            transfer.amount,
        );
    }

    // ── Flash loan ────────────────────────────────────────────────────────────

    const DEFAULT_FLASH_LOAN_FEE: u32 = 30;

    /// Set the flash loan fee in basis points (owner-only) (#184).
    #[only_owner]
    pub fn set_flash_loan_fee(env: Env, fee_bps: u32) {
        require_not_paused(&env);
        require_current_state(&env);
        if !(0..=1000).contains(&fee_bps) {
            panic_with_error!(&env, VaultError::FlashLoanFeeOutOfRange);
        }
        if Self::flash_loan_fee(env.clone()) == fee_bps {
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::FlashLoanFee, &fee_bps);
        events::flash_loan_fee_set(&env, fee_bps);
    }

    /// Query whether a funding round is currently active (#38).
    pub fn is_funding_round_active(env: Env) -> bool {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::FundingRoundActive)
            .unwrap_or(false)
    }

    /// Open a funding round — share transfers are blocked until it is closed (#38).
    #[only_owner]
    pub fn start_funding_round(env: Env) {
        require_current_state(&env);
        env.storage()
            .instance()
            .set(&VaultKey::FundingRoundActive, &true);
        events::funding_round_started(&env);
    }

    /// Close the active funding round, re-enabling share transfers (#38).
    #[only_owner]
    pub fn end_funding_round(env: Env) {
        require_current_state(&env);
        env.storage()
            .instance()
            .set(&VaultKey::FundingRoundActive, &false);
        events::funding_round_ended(&env);
    }

    /// Return the current flash loan fee in basis points (#184).
    pub fn flash_loan_fee(env: Env) -> u32 {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::FlashLoanFee)
            .unwrap_or(Self::DEFAULT_FLASH_LOAN_FEE)
    }

    /// Execute an uncollateralized flash loan of USDC capital (#184).
    pub fn execute_flash_loan(
        env: Env,
        initiator: Address,
        borrower: Address,
        amount: i128,
        data: Bytes,
    ) {
        require_not_paused(&env);
        require_current_state(&env);
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        initiator.require_auth();

        let fee_bps = Self::flash_loan_fee(env.clone()) as i128;
        let fee = amount
            .checked_mul(fee_bps)
            .and_then(|v| v.checked_div(BPS_SCALE))
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::FlashLoanFeeOutOfRange));
        if amount > claimable_liquidity(&env) {
            panic_with_error!(&env, VaultError::InsufficientLiquid);
        }
        let vault = env.current_contract_address();
        let token_address = storage::read_usdc_sac(&env);
        let token = soroban_sdk::token::TokenClient::new(&env, &token_address);
        let balance_before = token.balance(&vault);
        let required_balance = balance_before
            .checked_add(fee)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::FlashLoanFeeOutOfRange));
        // Block vault reentry while its NAV is temporarily reduced by the loan.
        env.storage()
            .instance()
            .set(&VaultKey::FlashLoanActive, &true);
        token.transfer(&vault, &borrower, &amount);
        let ok = FlashLoanReceiverClient::new(&env, &borrower)
            .flash_loan_callback(&initiator, &vault, &amount, &fee, &data);
        if !ok || token.balance(&vault) < required_balance {
            panic_with_error!(&env, VaultError::FlashLoanCallbackFailed);
        }
        env.storage().instance().remove(&VaultKey::FlashLoanActive);

        events::flash_loan(&env, &initiator, &borrower, amount, fee);
    }

    // ── Carbon credits ────────────────────────────────────────────────────────

    const CARBON_UNIT: i128 = 10_000_000_000;

    /// Set the carbon credit oracle address (owner-only) (#184).
    #[only_owner]
    pub fn set_carbon_oracle(env: Env, oracle: Address) {
        require_not_paused(&env);
        require_current_state(&env);
        let current: Option<Address> = env.storage().instance().get(&VaultKey::CarbonOracle);
        if current == Some(oracle.clone()) {
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::CarbonOracle, &oracle);
        events::carbon_oracle_set(&env, &oracle);
    }

    /// Set the price per carbon credit (carbon oracle only) (#184).
    ///
    /// Informational/reserved only (issue #456): this value is not read by
    /// `calculate_carbon_credits`/`issue_carbon_credits` — credit amounts are
    /// computed purely from `project.green_impact`. It is stored and surfaced
    /// via `export_regulatory_data` for off-chain/future use, not as an
    /// on-chain input to credit issuance.
    pub fn set_carbon_credit_price(env: Env, price: i128) {
        require_not_paused(&env);
        require_current_state(&env);
        let oracle: Address = env
            .storage()
            .instance()
            .get(&VaultKey::CarbonOracle)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::CarbonOracleNotSet));
        oracle.require_auth();

        if price <= 0 {
            panic_with_error!(&env, VaultError::CarbonPriceNotPositive);
        }
        if Self::carbon_credit_price(env.clone()) == price {
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::CarbonCreditPrice, &price);
        events::carbon_credit_price_set(&env, price);
    }

    /// Return the current carbon credit price (#184).
    pub fn carbon_credit_price(env: Env) -> i128 {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::CarbonCreditPrice)
            .unwrap_or(0)
    }

    /// Calculate carbon credit output based on investment amount and project green impact (#184).
    ///
    /// Panics with `AmountNotPositive` if `amount` is not positive (#403) -- a
    /// negative amount would otherwise silently produce a nonsensical negative
    /// `credits` value with no error, and only `issue_carbon_credits` (a
    /// separate caller) happened to reject that afterward.
    ///
    /// Emits `CarbonCreditsCalculated` on every call intentionally (#403): this
    /// is read-only and un-auth'd by design, mirroring `calculate_carbon_credits`
    /// being usable as a quote/preview before committing to `issue_carbon_credits`,
    /// so off-chain indexers can track calculation activity (e.g. for analytics
    /// on quoted-vs-issued credit volume) without requiring a state-mutating call.
    /// Each call still costs the caller their own transaction fee, which is
    /// sufficient to bound event-log spam for a function with no state to protect.
    pub fn calculate_carbon_credits(
        env: Env,
        project_id: u32,
        amount: i128,
    ) -> CarbonCreditCalculation {
        require_current_state(&env);
        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }
        let registry_addr: Address = storage::read_registry(&env);
        let registry = registry_interface::Client::new(&env, &registry_addr);
        let project = registry.get_project(&project_id);

        let credits = amount * (project.green_impact as i128) / Self::CARBON_UNIT;

        events::carbon_credits_calculated(&env, project_id, amount, credits);

        CarbonCreditCalculation {
            project_id,
            amount_invested: amount,
            credits,
        }
    }

    /// Issue carbon credits to a specified recipient (#184).
    ///
    /// Owner-only (#563): credits are a transferable, priced balance and
    /// `amount` is caller-supplied, so an ungated call was an unlimited mint.
    #[only_owner]
    pub fn issue_carbon_credits(env: Env, to: Address, project_id: u32, amount: i128) -> i128 {
        require_current_state(&env);
        let calc = Self::calculate_carbon_credits(env.clone(), project_id, amount);

        if calc.credits <= 0 {
            panic_with_error!(&env, VaultError::NoCarbonCreditsToIssue);
        }

        let prev: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::CarbonCreditBalance(to.clone()))
            .unwrap_or(0);
        env.storage().persistent().set(
            &VaultKey::CarbonCreditBalance(to.clone()),
            &(prev + calc.credits),
        );

        calc.credits
    }

    /// Transfer carbon credits between accounts (#184).
    pub fn transfer_carbon_credits(env: Env, from: Address, to: Address, amount: i128) {
        require_current_state(&env);
        from.require_auth();

        if amount <= 0 {
            panic_with_error!(&env, VaultError::AmountNotPositive);
        }

        // #564: from == to reads both balances as the same pre-write snapshot,
        // and the second .set() below would overwrite the first — doubling
        // the caller's balance for free instead of no-op'ing. Reject outright,
        // since a self-transfer has no legitimate purpose.
        if from == to {
            panic_with_error!(&env, VaultError::SelfTransferNotAllowed);
        }

        let prev_from: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::CarbonCreditBalance(from.clone()))
            .unwrap_or(0);
        if prev_from < amount {
            panic_with_error!(&env, VaultError::InsufficientCarbonCredits);
        }

        let prev_to: i128 = env
            .storage()
            .persistent()
            .get(&VaultKey::CarbonCreditBalance(to.clone()))
            .unwrap_or(0);

        env.storage().persistent().set(
            &VaultKey::CarbonCreditBalance(from.clone()),
            &(prev_from - amount),
        );
        env.storage().persistent().set(
            &VaultKey::CarbonCreditBalance(to.clone()),
            &(prev_to + amount),
        );

        events::carbon_credits_transferred(&env, &from, &to, amount);
    }

    /// Return the carbon credit balance for a given address (#184).
    pub fn carbon_credit_balance(env: Env, address: Address) -> i128 {
        require_current_state(&env);
        env.storage()
            .persistent()
            .get(&VaultKey::CarbonCreditBalance(address))
            .unwrap_or(0)
    }

    // ── Compliance / regulatory reporting ─────────────────────────────────────

    const MAX_COMPLIANCE_EVENTS: u64 = 1000;
    /// Maximum number of events `get_compliance_events` returns per call (#511, #707).
    // Leave one footprint entry for the contract instance within the 100-entry limit.
    const MAX_COMPLIANCE_EVENTS_PER_QUERY: u64 = 99;
    /// Maximum length in bytes for `event_type` and `data` fields in
    /// `record_compliance_event` (#718).
    const MAX_COMPLIANCE_FIELD_LEN: u32 = 256;

    /// Set the maximum transaction amount limit for compliance monitoring (owner-only) (#184).
    #[only_owner]
    pub fn set_max_transaction_amount(env: Env, amount: i128) {
        require_not_paused(&env);
        require_current_state(&env);
        if amount < 0 {
            panic_with_error!(&env, VaultError::NegativeMaxTransactionAmount);
        }
        if Self::max_transaction_amount(env.clone()) == amount {
            return;
        }
        env.storage()
            .instance()
            .set(&VaultKey::MaxTransactionAmount, &amount);
        events::max_transaction_amount_set(&env, amount);
    }

    /// Return the current compliance transaction limit (#184).
    pub fn max_transaction_amount(env: Env) -> i128 {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::MaxTransactionAmount)
            .unwrap_or(0)
    }

    /// Record a compliance or regulatory audit event in persistent storage (owner-only) (#184).
    #[only_owner]
    pub fn record_compliance_event(env: Env, event_type: String, data: String) {
        require_current_state(&env);
        // Bound the string fields so a single call cannot write an
        // arbitrarily large persistent entry (#718).
        if event_type.len() > Self::MAX_COMPLIANCE_FIELD_LEN {
            panic_with_error!(&env, VaultError::ComplianceFieldTooLong);
        }
        if data.len() > Self::MAX_COMPLIANCE_FIELD_LEN {
            panic_with_error!(&env, VaultError::ComplianceFieldTooLong);
        }
        let counter: u64 = env
            .storage()
            .instance()
            .get(&VaultKey::ComplianceEventCounter)
            .unwrap_or(0);
        let seq = counter + 1;

        let event = ComplianceEventData {
            seq,
            timestamp: env.ledger().timestamp(),
            event_type: event_type.clone(),
            data,
        };

        env.storage()
            .persistent()
            .set(&VaultKey::ComplianceEvent(seq), &event);
        env.storage()
            .instance()
            .set(&VaultKey::ComplianceEventCounter, &seq);

        if seq > Self::MAX_COMPLIANCE_EVENTS {
            let prune = seq - Self::MAX_COMPLIANCE_EVENTS;
            env.storage()
                .persistent()
                .remove(&VaultKey::ComplianceEvent(prune));
        }

        events::compliance_event_recorded(&env, seq, &event_type);
    }

    /// Retrieve a specific compliance event by sequence number (#184).
    pub fn get_compliance_event(env: Env, seq: u64) -> ComplianceEventData {
        require_current_state(&env);
        env.storage()
            .persistent()
            .get(&VaultKey::ComplianceEvent(seq))
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::ComplianceEventNotFound))
    }

    /// Retrieve a range of compliance events for reporting (#184).
    ///
    /// The range is inclusive and scans at most `MAX_COMPLIANCE_EVENTS_PER_QUERY`
    /// sequence numbers starting at `from`.
    pub fn get_compliance_events(env: Env, from: u64, to: u64) -> Vec<ComplianceEventData> {
        require_current_state(&env);
        if from > to {
            return Vec::new(&env);
        }
        // `from..=max` is inclusive, so the last seq is `from + LIMIT - 1` (#707).
        // No overflow: `to - from >= LIMIT` implies `from + LIMIT - 1 < to`.
        let max = if to - from >= Self::MAX_COMPLIANCE_EVENTS_PER_QUERY {
            from + Self::MAX_COMPLIANCE_EVENTS_PER_QUERY - 1
        } else {
            to
        };
        let mut events_vec = Vec::new(&env);
        for seq in from..=max {
            if let Some(event) = env
                .storage()
                .persistent()
                .get::<VaultKey, ComplianceEventData>(&VaultKey::ComplianceEvent(seq))
            {
                events_vec.push_back(event);
            }
        }
        events_vec
    }

    /// Paged compliance-event view with continuation sequence and retention bounds (#1053).
    ///
    /// Scans at most `MAX_COMPLIANCE_EVENTS_PER_QUERY` sequence numbers starting at
    /// `from`, returning only the events that are still present in persistent storage
    /// (pruned entries are skipped transparently).  The returned `next_seq` is the
    /// sequence number to pass as `from` on the next call; when `next_seq > retention_end`
    /// the client has reached the end of the log.  `retention_start` and `retention_end`
    /// reflect the current retention window and can be used to bound the initial `from`.
    pub fn get_compliance_events_page(env: Env, from: u64) -> ComplianceEventPage {
        require_current_state(&env);
        let retention_end: u64 = env
            .storage()
            .instance()
            .get(&VaultKey::ComplianceEventCounter)
            .unwrap_or(0);
        // The oldest retained sequence is `retention_end - MAX_COMPLIANCE_EVENTS + 1`
        // (clamped to 1 so we never produce sequence 0, which is never written).
        let retention_start: u64 = if retention_end >= Self::MAX_COMPLIANCE_EVENTS {
            retention_end - Self::MAX_COMPLIANCE_EVENTS + 1
        } else {
            1
        };
        // Clamp `from` into the retention window so callers that start below it still work.
        let start = from.max(retention_start);
        let scan_end = if retention_end.saturating_sub(start) >= Self::MAX_COMPLIANCE_EVENTS_PER_QUERY {
            start + Self::MAX_COMPLIANCE_EVENTS_PER_QUERY - 1
        } else {
            retention_end
        };
        let mut events_vec = Vec::new(&env);
        for seq in start..=scan_end {
            if let Some(event) = env
                .storage()
                .persistent()
                .get::<VaultKey, ComplianceEventData>(&VaultKey::ComplianceEvent(seq))
            {
                events_vec.push_back(event);
            }
        }
        // `next_seq` is the first sequence after the scanned window.
        let next_seq = scan_end + 1;
        ComplianceEventPage {
            events: events_vec,
            next_seq,
            retention_start,
            retention_end,
        }
    }

    /// Capture a snapshot of key vault metrics for regulatory reporting (owner-only) (#184).
    #[only_owner]
    pub fn take_reporting_snapshot(env: Env) {
        require_current_state(&env);
        let snapshot = ReportingSnapshotData {
            timestamp: env.ledger().timestamp(),
            total_assets: Self::total_assets(env.clone()),
            total_supply: Base::total_supply(&env),
            total_investments: env
                .storage()
                .persistent()
                .get(&VaultKey::TotalInvestments)
                .unwrap_or(0),
        };
        env.storage()
            .instance()
            .set(&VaultKey::ReportingSnapshot, &snapshot);
        events::reporting_snapshot_taken(&env, snapshot.timestamp);
    }

    /// Retrieve the most recent regulatory reporting snapshot (#184).
    pub fn get_latest_snapshot(env: Env) -> ReportingSnapshotData {
        require_current_state(&env);
        env.storage()
            .instance()
            .get(&VaultKey::ReportingSnapshot)
            .unwrap_or_else(|| panic_with_error!(&env, VaultError::NoSnapshotTaken))
    }

    /// Export a full regulatory report combining current metrics and recent audit events (#184).
    pub fn export_regulatory_data(env: Env) -> RegulatoryReport {
        require_current_state(&env);
        let snapshot = env
            .storage()
            .instance()
            .get(&VaultKey::ReportingSnapshot)
            .unwrap_or(ReportingSnapshotData {
                timestamp: 0,
                total_assets: Self::total_assets(env.clone()),
                total_supply: Base::total_supply(&env),
                total_investments: env
                    .storage()
                    .persistent()
                    .get(&VaultKey::TotalInvestments)
                    .unwrap_or(0),
            });

        let counter: u64 = env
            .storage()
            .instance()
            .get(&VaultKey::ComplianceEventCounter)
            .unwrap_or(0);

        let start = if counter > 50 { counter - 50 + 1 } else { 1 };
        let recent_events = Self::get_compliance_events(env.clone(), start, counter);

        let max_amount = Self::max_transaction_amount(env.clone());
        let carbon_price = Self::carbon_credit_price(env.clone());

        RegulatoryReport {
            snapshot,
            recent_events,
            max_transaction_amount: max_amount,
            carbon_credit_price: carbon_price,
        }
    }
}

fn read_i128(env: &Env, key: &VaultKey) -> i128 {
    env.storage().persistent().get(key).unwrap_or(0)
}

fn is_settled(env: &Env, project_id: u32) -> bool {
    env.storage()
        .persistent()
        .get(&VaultKey::ProjectSettled(project_id))
        .unwrap_or(false)
}

fn require_not_settled(env: &Env, project_id: u32) {
    if is_settled(env, project_id) {
        panic_with_error!(env, VaultError::ProjectAlreadySettled);
    }
}

/// Reduce a project's outstanding investment (and the vault-wide total) by
/// `amount`, which the caller has already capped at the outstanding balance.
fn reduce_outstanding(env: &Env, project_id: u32, amount: i128) {
    let outstanding = read_i128(env, &VaultKey::ProjectInvestment(project_id));
    env.storage().persistent().set(
        &VaultKey::ProjectInvestment(project_id),
        &(outstanding - amount),
    );
    let total = read_i128(env, &VaultKey::TotalInvestments);
    env.storage()
        .persistent()
        .set(&VaultKey::TotalInvestments, &(total - amount));
}

fn fund_project_internal(env: Env, project_id: u32, amount: i128) {
    require_current_state(&env);
    if amount <= 0 {
        panic_with_error!(&env, VaultError::AmountNotPositive);
    }
    // IDs start at 1; reject 0 before the cross-contract call (#87).
    if project_id == 0 {
        panic_with_error!(&env, VaultError::ProjectNotFound);
    }
    check_max_transaction_amount(&env, amount);
    require_not_settled(&env, project_id);

    let registry_addr: Address = storage::read_registry(&env);
    let registry = registry_interface::Client::new(&env, &registry_addr);

    // The registry's own getters (including get_project) remain callable
    // while it's paused — only its state-mutating operations are blocked.
    // Explicitly reject new funding while the registry is paused (#72, #263):
    // scores/whitelist could be frozen mid-review, so treating the registry's
    // pause as "don't deploy new capital against this data" is safer than
    // silently funding against a registry an admin has intentionally halted.
    if registry.is_paused() {
        panic_with_error!(&env, VaultError::RegistryPaused);
    }

    // Removed total_projects() call — get_project() panics with ProjectNotFound
    // if the ID is unknown, so a separate bounds-check cross-contract call is
    // redundant and adds significant gas overhead (#87).
    let project = registry.get_project(&project_id);

    // Prevent the vault admin from funding a project they themselves own (#14).
    // fund_project/fund_project_with_approvals/batch_fund_projects all funnel
    // through here and are admin-gated, so without this check the admin could
    // create a project as themselves in the registry and self-fund it, moving
    // vault USDC to their own address disguised as legitimate project funding.
    if Some(project.owner.clone()) == get_owner(&env) {
        panic_with_error!(&env, VaultError::SelfFundingNotAllowed);
    }

    let min_credit: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::MinCreditQuality)
        .unwrap_or(0);
    let min_green: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::MinGreenImpact)
        .unwrap_or(0);
    if project.credit_quality < min_credit {
        panic_with_error!(&env, VaultError::BelowMinCreditQuality);
    }
    if project.green_impact < min_green {
        panic_with_error!(&env, VaultError::BelowMinGreenImpact);
    }

    // Enforce the per-project investment cap before committing any USDC (#32).
    let cap: i128 = env
        .storage()
        .instance()
        .get(&VaultKey::MaxInvestmentPerProject)
        .unwrap_or(MAX_INVESTMENT_PER_PROJECT);
    let current_investment: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::ProjectInvestment(project_id))
        .unwrap_or(0);
    if current_investment + amount > cap {
        panic_with_error!(&env, VaultError::InvestmentCapExceeded);
    }

    let usdc_sac: Address = storage::read_usdc_sac(&env);
    let liquid = soroban_sdk::token::TokenClient::new(&env, &usdc_sac)
        .balance(&env.current_contract_address());

    let insurance_reserve: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::InsuranceFund)
        .unwrap_or(0);
    let available = liquid - insurance_reserve;

    if amount > available {
        panic_with_error!(&env, VaultError::InsufficientDeployable);
    }

    soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
        &env.current_contract_address(),
        &project.owner,
        &amount,
    );

    let prev: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::ProjectInvestment(project_id))
        .unwrap_or(0);
    env.storage()
        .persistent()
        .set(&VaultKey::ProjectInvestment(project_id), &(prev + amount));

    // Record the first funding timestamp for time-weighted returns (#34).
    // Only set once — subsequent fund_project calls don't shift the origin.
    let ts_key = VaultKey::InvestmentTimestamp(project_id);
    if !env.storage().persistent().has(&ts_key) {
        env.storage()
            .persistent()
            .set(&ts_key, &env.ledger().timestamp());
    }

    let total_inv: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::TotalInvestments)
        .unwrap_or(0);
    env.storage()
        .persistent()
        .set(&VaultKey::TotalInvestments, &(total_inv + amount));

    // Invalidate expected-returns cache so next get_expected_returns recomputes (#746).
    env.storage()
        .persistent()
        .remove(&VaultKey::CachedExpectedReturns);

    events::project_funded(&env, project_id, amount, &project.owner);
}

fn receive_yield_internal(env: Env, from: Address, amount: i128) {
    require_current_state(&env);
    from.require_auth();
    if amount <= 0 {
        panic_with_error!(&env, VaultError::YieldAmountNotPositive);
    }
    let total_shares = Base::total_supply(&env);
    if total_shares == 0 {
        panic_with_error!(&env, VaultError::NoSharesOutstanding);
    }

    let usdc_sac: Address = storage::read_usdc_sac(&env);
    soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
        &from,
        env.current_contract_address(),
        &amount,
    );

    let delta = amount * YIELD_SCALE / total_shares;
    let accum: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::YieldPerShareAccum)
        .unwrap_or(0);
    env.storage()
        .persistent()
        .set(&VaultKey::YieldPerShareAccum, &(accum + delta));

    // #738 — track unclaimed yield so total_assets can exclude it.
    // The USDC just received is also sitting in the vault's liquid balance
    // (lifting NAV), and is separately claimable via claim_yield. Without
    // excluding it, the same yield is counted twice: once as share price
    // appreciation and once as a claimable amount.
    let unclaimed: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::UnclaimedYield)
        .unwrap_or(0);
    env.storage()
        .persistent()
        .set(&VaultKey::UnclaimedYield, &(unclaimed + amount));

    events::yield_received(&env, &from, amount);
}

/// Checkpoint an account's YieldDebt to the current accumulator (#736, #737).
///
/// Must be called BEFORE every balance change (mint, burn, transfer) so the
/// account's pending yield is settled at the old share balance and they can
/// never claim yield that accrued before they held their current shares.
fn settle_yield_debt(env: &Env, account: &Address) {
    let accum: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::YieldPerShareAccum)
        .unwrap_or(0);
    env.storage()
        .persistent()
        .set(&VaultKey::YieldDebt(account.clone()), &accum);
}

/// Settle both sides of a transfer before the balance change (#737).
/// Without this, a holder could claim yield, transfer shares to a fresh
/// address with zero debt, and claim the same yield again.
fn settle_yield_debt_transfer(env: &Env, from: &Address, to: &Address) {
    settle_yield_debt(env, from);
    settle_yield_debt(env, to);
}

fn claim_insurance_internal(env: Env, project_id: u32, recipient: Address, amount: i128) {
    require_current_state(&env);
    if amount <= 0 {
        panic_with_error!(&env, VaultError::ClaimAmountNotPositive);
    }
    check_max_transaction_amount(&env, amount);
    // Only a loss the vault actually booked can be claimed (#565, #700): the
    // project must have been settled via `settle_project` (which requires
    // the registry to know it and report it mature) with principal written
    // off as impairment, and the claim can't exceed that write-off. This
    // rules out made-up project ids and active or fully repaid projects.
    let settled: bool = env
        .storage()
        .persistent()
        .get(&VaultKey::ProjectSettled(project_id))
        .unwrap_or(false);
    let impairment = read_i128(&env, &VaultKey::ProjectImpairment(project_id));
    if !settled || impairment <= 0 {
        panic_with_error!(&env, VaultError::ProjectNotImpaired);
    }
    if amount > impairment {
        panic_with_error!(&env, VaultError::ClaimExceedsImpairment);
    }
    let already_claimed: bool = env
        .storage()
        .persistent()
        .get(&VaultKey::InsuranceClaimed(project_id))
        .unwrap_or(false);
    if already_claimed {
        panic_with_error!(&env, VaultError::InsuranceAlreadyClaimed);
    }
    let fund: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::InsuranceFund)
        .unwrap_or(0);
    if amount > fund {
        panic_with_error!(&env, VaultError::InsufficientInsurance);
    }

    env.storage()
        .persistent()
        .set(&VaultKey::InsuranceClaimed(project_id), &true);
    env.storage()
        .persistent()
        .set(&VaultKey::InsuranceFund, &(fund - amount));

    let usdc_sac: Address = storage::read_usdc_sac(&env);
    soroban_sdk::token::TokenClient::new(&env, &usdc_sac).transfer(
        &env.current_contract_address(),
        &recipient,
        &amount,
    );

    events::insurance_claimed(&env, project_id, &recipient, amount);
}

/// Thin wrapper around the shared `multisig` crate (#459) mapping its
/// generic errors onto this contract's own `VaultError` codes.
fn validate_multisig_config(env: &Env, signers: &Vec<Address>, threshold: u32) {
    if let Err(e) = multisig::validate_multisig_config(signers, threshold, MAX_MULTISIG_SIGNERS) {
        match e {
            multisig::ConfigError::TooManySigners => {
                panic_with_error!(env, VaultError::TooManyMultiSigSigners)
            }
            multisig::ConfigError::InvalidThreshold => {
                panic_with_error!(env, VaultError::InvalidMultiSigThreshold)
            }
            multisig::ConfigError::DuplicateSigner => {
                panic_with_error!(env, VaultError::DuplicateApproval)
            }
        }
    }
}

fn require_admin_approval(env: &Env, approvals: Vec<Address>) {
    let threshold: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::MultiSigThreshold)
        .unwrap_or(0);
    let signers: Vec<Address> = env
        .storage()
        .instance()
        .get(&VaultKey::MultiSigSigners)
        .unwrap_or_else(|| Vec::new(env));
    let owner = stellar_access::ownable::get_owner(env).unwrap();
    if let Err(e) = multisig::require_admin_approval(&owner, threshold, &signers, approvals) {
        match e {
            multisig::ApprovalError::InvalidThreshold => {
                panic_with_error!(env, VaultError::InvalidMultiSigThreshold)
            }
            multisig::ApprovalError::DuplicateApproval => {
                panic_with_error!(env, VaultError::DuplicateApproval)
            }
            multisig::ApprovalError::NotSigner => {
                panic_with_error!(env, VaultError::NotMultiSigSigner)
            }
            multisig::ApprovalError::InsufficientApprovals => {
                panic_with_error!(env, VaultError::InsufficientApprovals)
            }
        }
    }
}

fn require_multisig_disabled(env: &Env) {
    let threshold: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::MultiSigThreshold)
        .unwrap_or(0);
    if !multisig::is_multisig_disabled(threshold) {
        panic_with_error!(env, VaultError::MultisigEnabledUseApprovedVariant);
    }
}

fn read_state_version(env: &Env) -> u32 {
    env.storage()
        .instance()
        .get(&VaultKey::StateVersion)
        .unwrap_or(0)
}

fn require_current_state(env: &Env) {
    if env
        .storage()
        .instance()
        .get(&VaultKey::FlashLoanActive)
        .unwrap_or(false)
    {
        panic_with_error!(env, VaultError::FlashLoanCallbackFailed);
    }
    if read_state_version(env) != STATE_VERSION {
        panic_with_error!(env, VaultError::UnsupportedStateVersion);
    }
}

/// Maximum wall-clock seconds a per-operation pause may remain active before it
/// expires automatically. After `PAUSE_MAX_DURATION_SECONDS` have elapsed since
/// the pause was set, the guard functions treat the pause as lifted without
/// requiring an explicit unpause call (#945).
const PAUSE_MAX_DURATION_SECONDS: u64 = 86_400; // 24 hours

fn require_not_paused(env: &Env) {
    let paused: bool = env
/// Enforce the configured compliance transaction limit, if any (#457).
/// `0` (the default) means "no limit configured" — matches the documented
/// convention for `MaxTransactionAmount`.
/// Fixed-point scale of `share_price()` (#617): 10^7, matching token decimals.
const SHARE_PRICE_SCALE: i128 = 10_000_000;

/// NAV without side effects: liquid USDC + investments + expected returns.
/// `total_assets()` wraps this and additionally caches the result; the
/// read-only views (#617) call this directly so they never write storage.
fn read_total_assets(env: &Env) -> i128 {
    let investments: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::TotalInvestments)
        .unwrap_or(0);
    let expected = InvestmentVault::get_expected_returns(env.clone());
    // Queued redemptions are already owed to burned shares; they are a
    // liability of the vault, not an asset of the remaining holders (#613).
    // Insurance fund is reserved for claims, not depositor NAV (#745).
    let insurance_fund: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::InsuranceFund)
        .unwrap_or(0);
    //
    // #738 — unclaimed yield is a liability to the holders who will claim it,
    // not an asset of the current share price. Without this subtraction the
    // same USDC is counted twice: once as NAV (share price) and once as a
    // separately claimable amount via claim_yield.
    let unclaimed: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::UnclaimedYield)
        .unwrap_or(0);
    liquid_usdc(env) + investments + expected - queued_liabilities(env) - insurance_fund - unclaimed
}

fn queued_liabilities(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&VaultKey::QueuedLiabilities)
        .unwrap_or(0)
}

fn set_queued_liabilities(env: &Env, value: i128) {
    env.storage()
        .persistent()
        .set(&VaultKey::QueuedLiabilities, &value);
}

fn liquid_usdc(env: &Env) -> i128 {
    let usdc_sac: Address = storage::read_usdc_sac(env);
    soroban_sdk::token::TokenClient::new(env, &usdc_sac).balance(&env.current_contract_address())
}

/// Claimable liquidity for queue settlement: balance minus the insurance fund
/// reserve and outstanding yield obligations (#762). Queued redeemers must not
/// be able to drain USDC reserved for insurance or unclaimed yield.
fn claimable_liquidity(env: &Env) -> i128 {
    let balance = liquid_usdc(env);
    let insurance_fund: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::InsuranceFund)
        .unwrap_or(0);
    let outstanding_yield: i128 = env
        .storage()
        .persistent()
        .get(&VaultKey::UnclaimedYield)
        .unwrap_or(0);
    (balance - insurance_fund - outstanding_yield).max(0)
}

/// Virtual share offset to prevent first-depositor / donation share-inflation
/// attacks (#744). Uses the ERC-4626 decimals-offset pattern.
///
/// **Known limitation (#957):** this offset (1 000 stroops = 0.0001 USDC) is
/// applied only during share *minting* (`convert_to_shares` / `shares_for_assets`).
/// `convert_to_assets` and `assets_for_shares` do not apply the offset on
/// redemption, so the asymmetry means the protection weakens as the donation
/// grows relative to the offset. The test `test_donation_attack_virtual_offset_bounds_victim_loss`
/// exercises the attack scenario and will fail if the offset is insufficient.
const VIRTUAL_SHARES_OFFSET: i128 = 1_000;

/// Same formula as `convert_to_shares`, without caching NAV.
/// Uses virtual shares/assets offset to prevent donation-based inflation (#744).
fn shares_for_assets(env: &Env, usdc_amount: i128) -> i128 {
    let total_assets = read_total_assets(env);
    let total_shares = Base::total_supply(env);
    // Virtual offset: shares = usdc * (total_shares + VIRTUAL) / (total_assets + VIRTUAL)
    let virtual_shares = total_shares + VIRTUAL_SHARES_OFFSET;
    let virtual_assets = total_assets + VIRTUAL_SHARES_OFFSET;
    if virtual_shares == virtual_assets || virtual_shares <= 0 || virtual_assets <= 0 {
        usdc_amount
    } else {
        usdc_amount * virtual_shares / virtual_assets
    }
}

/// Same formula as `convert_to_assets`, without caching NAV.
fn assets_for_shares(env: &Env, shares_amount: i128) -> i128 {
    let total_assets = read_total_assets(env);
    let total_shares = Base::total_supply(env);
    if total_shares == 0 || total_assets == 0 {
        0
    } else {
        shares_amount * total_assets / total_shares
    }
}

/// Like `assets_for_shares`, but 1:1 on an empty vault (the first-deposit
/// rate), for converting supply headroom in `max_deposit`.
fn assets_for_shares_or_one_to_one(env: &Env, shares_amount: i128) -> i128 {
    let total_assets = read_total_assets(env);
    let total_shares = Base::total_supply(env);
    if total_shares == 0 || total_assets == 0 {
        shares_amount
    } else {
        shares_amount
            .checked_mul(total_assets)
            .map(|v| v / total_shares)
            .unwrap_or(i128::MAX)
    }
}

/// Amount checks shared by `deposit` and `preview_deposit`.
fn validate_deposit_amount(env: &Env, usdc_amount: i128) {
    if usdc_amount <= 0 {
        panic_with_error!(env, VaultError::AmountNotPositive);
    }
    if usdc_amount < MIN_DEPOSIT {
        panic_with_error!(env, VaultError::DepositBelowMinimum);
    }
    if usdc_amount > MAX_DEPOSIT {
        panic_with_error!(env, VaultError::DepositExceedsMaximum);
    }
    check_max_transaction_amount(env, usdc_amount);
}

/// `(insurance_premium, management_fee, investable)` for a deposit of
/// `usdc_amount`. Shared by `deposit` and `preview_deposit` (#617).
fn deposit_breakdown(env: &Env, usdc_amount: i128) -> (i128, i128, i128) {
    let premium = usdc_amount * INSURANCE_PREMIUM_BPS / BPS_SCALE;
    let fee_bps: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::ManagementFeeBps)
        .unwrap_or(0);
    let volume_threshold: Option<i128> =
        env.storage().instance().get(&VaultKey::VolumeTierThreshold);
    let volume_tier_bps: Option<u32> = env.storage().instance().get(&VaultKey::VolumeTierFeeBps);
    let effective_fee_bps =
        logic::calculate_dynamic_fee_bps(usdc_amount, fee_bps, volume_threshold, volume_tier_bps);
    let fee_amount = logic::calculate_performance_fee(usdc_amount, effective_fee_bps);
    (premium, fee_amount, usdc_amount - premium - fee_amount)
}

/// Lowest management fee any deposit could pay (flat vs. volume tier).
fn min_deposit_fee_bps(env: &Env) -> u32 {
    let fee_bps: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::ManagementFeeBps)
        .unwrap_or(0);
    let volume_tier_bps: Option<u32> = env.storage().instance().get(&VaultKey::VolumeTierFeeBps);
    match volume_tier_bps {
        Some(tier) if tier < fee_bps => tier,
        _ => fee_bps,
    }
}

/// Graduated withdrawal limit (#45): the max USDC a single withdrawal may
/// return at the given utilization. Shared by `withdraw` and the views.
fn withdraw_tier_limit(liquid: i128, utilization_bps: u32) -> i128 {
    if utilization_bps >= UTIL_HIGH_BPS {
        liquid * HIGH_TIER_PCT / 100
    } else if utilization_bps >= UTIL_MED_BPS {
        liquid * MED_TIER_PCT / 100
    } else if utilization_bps >= UTIL_LOW_BPS {
        liquid * LOW_TIER_PCT / 100
    } else {
        i128::MAX
    }
}

fn max_transaction_amount(env: &Env) -> i128 {
    env.storage()
        .instance()
        .get(&VaultKey::MaxTransactionAmount)
        .unwrap_or(0)
}

fn vault_paused(env: &Env) -> bool {
    env.storage()
        .instance()
        .get(&VaultKey::Paused)
        .unwrap_or(false)
        || InvestmentVault::is_deposits_paused(env.clone())
        || InvestmentVault::is_withdrawals_paused(env.clone())
}

/// Non-panicking form of `check_deposit_lock` (#33).
fn is_deposit_locked(env: &Env, address: &Address) -> bool {
    env.storage()
        .persistent()
        .get::<_, u64>(&VaultKey::LastDeposit(address.clone()))
        .map(|deposited_at| env.ledger().timestamp() < deposited_at + MIN_LOCK_PERIOD)
        .unwrap_or(false)
}

fn check_max_transaction_amount(env: &Env, amount: i128) {
    let max: i128 = env
        .storage()
        .instance()
        .get(&VaultKey::MaxTransactionAmount)
        .unwrap_or(0);
    if max > 0 && amount > max {
        panic_with_error!(env, VaultError::ExceedsMaxTransactionAmount);
    }
}

fn require_not_paused(env: &Env) {
    if vault_paused(env) {
        panic_with_error!(env, VaultError::Paused);
    }
}

fn is_pause_active(env: &Env, start_key: &VaultKey) -> bool {
    let start: u64 = match env.storage().instance().get(start_key) {
        Some(t) => t,
        None => return false,
    };
    env.ledger().timestamp().saturating_sub(start) < PAUSE_MAX_DURATION_SECONDS
}

fn require_deposits_not_paused(env: &Env) {
    let paused: bool = env
        .storage()
        .instance()
        .get(&VaultKey::DepositsPaused)
        .unwrap_or(false);
    if paused && is_pause_active(env, &VaultKey::DepositsPauseStart) {
        panic_with_error!(env, VaultError::DepositsPaused);
    }
}

fn require_withdrawals_not_paused(env: &Env) {
    let paused: bool = env
        .storage()
        .instance()
        .get(&VaultKey::WithdrawalsPaused)
        .unwrap_or(false);
    if paused && is_pause_active(env, &VaultKey::WithdrawalsPauseStart) {
        panic_with_error!(env, VaultError::WithdrawalsPaused);
    }
}

/// Panics unless `caller` is the configured emergency admin (#43).
fn require_emergency_admin(env: &Env, caller: &Address) {
    let emergency_admin: Option<Address> = env.storage().instance().get(&VaultKey::EmergencyAdmin);
    if emergency_admin.as_ref() != Some(caller) {
        panic_with_error!(env, VaultError::NotEmergencyAdmin);
    }
}

/// Shared transfer restriction checks used by both `transfer` and
/// `transfer_from` (#739). Blocks transfers to the vault's own address and
/// transfers during an active funding round.
fn check_transfer_restrictions(e: &Env, to: &Address) {
    // Soroban has no zero address; the vault's own address is the closest
    // equivalent — shares sent here can never be recovered (#118).
    if *to == e.current_contract_address() {
        panic_with_error!(e, VaultError::TransferToVaultBlocked);
    }
    // Block share transfers while a funding round is active to prevent
    // vault-accounting manipulation during project funding (#38).
    let round_active: bool = e
        .storage()
        .instance()
        .get(&VaultKey::FundingRoundActive)
        .unwrap_or(false);
    if round_active {
        panic_with_error!(e, VaultError::FundingRoundActive);
    }
}

/// Record the current ledger timestamp as the depositor's lock origin (#33).
/// The lock prevents withdrawal for MIN_LOCK_PERIOD seconds after each deposit,
/// blocking flash-deposit-withdraw attacks that could manipulate share pricing.
fn lock_deposit(env: &Env, address: &Address) {
    env.storage().persistent().set(
        &VaultKey::LastDeposit(address.clone()),
        &env.ledger().timestamp(),
    );
    // Also record the ledger sequence for the configurable withdrawal
    // window (#530).
    env.storage().persistent().set(
        &VaultKey::LastDepositLedger(address.clone()),
        &env.ledger().sequence(),
    );
}

/// Reject a withdrawal if the caller's deposit lock has not yet expired (#33).
fn check_deposit_lock(env: &Env, address: &Address) {
    if let Some(deposited_at) = env
        .storage()
        .persistent()
        .get::<_, u64>(&VaultKey::LastDeposit(address.clone()))
    {
        if env.ledger().timestamp() < deposited_at + MIN_LOCK_PERIOD {
            panic_with_error!(env, VaultError::DepositLocked);
        }
    }

    // Configurable ledger-based withdrawal window (#36, #530). Enforced in
    // addition to the time-based MIN_LOCK_PERIOD, so set_withdrawal_window
    // actually changes how soon an investor can exit after depositing.
    let window: u32 = env
        .storage()
        .instance()
        .get(&VaultKey::WithdrawalWindowLedgers)
        .unwrap_or(1);
    if window > 0 {
        if let Some(deposit_ledger) = env
            .storage()
            .persistent()
            .get::<_, u32>(&VaultKey::LastDepositLedger(address.clone()))
        {
            if env.ledger().sequence() < deposit_ledger.saturating_add(window) {
                panic_with_error!(env, VaultError::DepositLocked);
            }
        }
    }
}

#[contractimpl]
impl InvestmentVault {
    /// Pause deposits only (#750). Owner or emergency admin.
    /// Paused state expires after `PAUSE_MAX_DURATION_SECONDS` unless renewed.
    #[only_owner]
    pub fn pause_deposits(env: Env) {
        env.storage()
            .instance()
            .set(&VaultKey::PausedBy, &String::from_str(&env, "owner"));
        let now = env.ledger().timestamp();
        env.storage()
            .instance()
            .set(&VaultKey::DepositsPaused, &true);
        env.storage().instance().set(
            &VaultKey::DepositsPausedUntil,
            &(now + PAUSE_MAX_DURATION_SECONDS),
        );
        events::paused(&env);
    }

    /// Pause withdrawals only (#750). Owner or emergency admin.
    /// Paused state expires after `PAUSE_MAX_DURATION_SECONDS` unless renewed.
    #[only_owner]
    pub fn pause_withdrawals(env: Env) {
        env.storage()
            .instance()
            .set(&VaultKey::PausedBy, &String::from_str(&env, "owner"));
        let now = env.ledger().timestamp();
        env.storage()
            .instance()
            .set(&VaultKey::WithdrawalsPaused, &true);
        env.storage().instance().set(
            &VaultKey::WithdrawalsPausedUntil,
            &(now + PAUSE_MAX_DURATION_SECONDS),
        );
        events::paused(&env);
    }

    /// Pause both deposits and withdrawals (#750). Owner or emergency admin.
    /// Both paused states expire after `PAUSE_MAX_DURATION_SECONDS` unless renewed.
    #[only_owner]
    pub fn pause(env: Env) {
        env.storage()
            .instance()
            .set(&VaultKey::PausedBy, &String::from_str(&env, "owner"));
        let now = env.ledger().timestamp();
        env.storage()
            .instance()
            .set(&VaultKey::DepositsPaused, &true);
        env.storage().instance().set(
            &VaultKey::DepositsPausedUntil,
            &(now + PAUSE_MAX_DURATION_SECONDS),
        );
        env.storage()
            .instance()
            .set(&VaultKey::WithdrawalsPaused, &true);
        env.storage().instance().set(
            &VaultKey::WithdrawalsPausedUntil,
            &(now + PAUSE_MAX_DURATION_SECONDS),
        );
        events::paused(&env);
    }

    /// Unpause deposits (#750). Owner or emergency admin.
    #[only_owner]
    pub fn unpause_deposits(env: Env) {
        env.storage()
            .instance()
            .set(&VaultKey::DepositsPaused, &false);
        env.storage()
            .instance()
            .remove(&VaultKey::DepositsPausedUntil);
        events::unpaused(&env);
    }

    /// Unpause withdrawals (#750). Owner or emergency admin.
    #[only_owner]
    pub fn unpause_withdrawals(env: Env) {
        env.storage()
            .instance()
            .set(&VaultKey::WithdrawalsPaused, &false);
        env.storage()
            .instance()
            .remove(&VaultKey::WithdrawalsPausedUntil);
        events::unpaused(&env);
    }

    /// Unpause both deposits and withdrawals (#750). Owner or emergency admin.
    #[only_owner]
    pub fn unpause(env: Env) {
        env.storage().instance().remove(&VaultKey::Paused);
        env.storage().instance().remove(&VaultKey::PausedBy);
        env.storage()
            .instance()
            .set(&VaultKey::DepositsPaused, &false);
        env.storage()
            .instance()
            .remove(&VaultKey::DepositsPausedUntil);
        env.storage()
            .instance()
            .set(&VaultKey::WithdrawalsPaused, &false);
        env.storage()
            .instance()
            .remove(&VaultKey::WithdrawalsPausedUntil);
        events::unpaused(&env);
    }

    /// Return whether deposits are currently paused (#750).
    pub fn is_deposits_paused(env: Env) -> bool {
        if env
            .storage()
            .instance()
            .get(&VaultKey::Paused)
            .unwrap_or(false)
        {
            return true;
        }
        let paused: bool = env
            .storage()
            .instance()
            .get(&VaultKey::DepositsPaused)
            .unwrap_or(false);
        if !paused {
            return false;
        }
        // Check expiry (#750): pause expires unless renewed.
        let paused_until: Option<u64> =
            env.storage().instance().get(&VaultKey::DepositsPausedUntil);
        if let Some(until) = paused_until {
            if env.ledger().timestamp() >= until {
                // Auto-expire
                env.storage()
                    .instance()
                    .set(&VaultKey::DepositsPaused, &false);
                env.storage()
                    .instance()
                    .remove(&VaultKey::DepositsPausedUntil);
                return false;
            }
        }
        true
    }

    /// Return whether withdrawals are currently paused (#750).
    pub fn is_withdrawals_paused(env: Env) -> bool {
        if env
            .storage()
            .instance()
            .get(&VaultKey::Paused)
            .unwrap_or(false)
        {
            return true;
        }
        let paused: bool = env
            .storage()
            .instance()
            .get(&VaultKey::WithdrawalsPaused)
            .unwrap_or(false);
        if !paused {
            return false;
        }
        // Check expiry (#750): pause expires unless renewed.
        let paused_until: Option<u64> = env
            .storage()
            .instance()
            .get(&VaultKey::WithdrawalsPausedUntil);
        if let Some(until) = paused_until {
            if env.ledger().timestamp() >= until {
                // Auto-expire
                env.storage()
                    .instance()
                    .set(&VaultKey::WithdrawalsPaused, &false);
                env.storage()
                    .instance()
                    .remove(&VaultKey::WithdrawalsPausedUntil);
                return false;
            }
        }
        true
    }

    /// Return whether the vault is currently paused (#72, #750).
    /// True if either deposits or withdrawals are paused.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&VaultKey::Paused)
            .unwrap_or(false)
            || Self::is_deposits_paused(env.clone())
            || Self::is_withdrawals_paused(env)
    }

    /// Set (or clear, via `None`) the emergency-admin address. Owner-only (#43).
    ///
    /// The emergency admin may call `emergency_pause`/`emergency_unpause` without
    /// holding full owner privileges — intended for a fast-response operational
    /// role, separate from the owner who manages funding, fees, etc.
    #[only_owner]
    pub fn set_emergency_admin(env: Env, emergency_admin: Option<Address>) {
        match &emergency_admin {
            Some(addr) => env
                .storage()
                .instance()
                .set(&VaultKey::EmergencyAdmin, addr),
            None => env.storage().instance().remove(&VaultKey::EmergencyAdmin),
        }
        events::emergency_admin_changed(&env, emergency_admin);
    }

    /// Return the configured emergency-admin address, if any.
    pub fn get_emergency_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&VaultKey::EmergencyAdmin)
    }

    /// Pause the vault as the emergency admin, without requiring owner auth (#43).
    pub fn emergency_pause(env: Env, caller: Address) {
        caller.require_auth();
        require_emergency_admin(&env, &caller);
        env.storage().instance().set(&VaultKey::Paused, &true);
        env.storage()
            .instance()
            .set(&VaultKey::PausedBy, &String::from_str(&env, "emergency"));
        events::paused(&env);
    }

    /// Unpause the vault as the emergency admin, without requiring owner auth (#43).
    /// The emergency admin can only unpause if they were the one who paused it (#763).
    pub fn emergency_unpause(env: Env, caller: Address) {
        caller.require_auth();
        require_emergency_admin(&env, &caller);
        // Only allow emergency admin to unpause if they paused it (#763).
        // If the owner paused it, only the owner can unpause.
        let paused_by: Option<String> = env.storage().instance().get(&VaultKey::PausedBy);
        if paused_by != Some(String::from_str(&env, "emergency")) {
            panic_with_error!(&env, VaultError::NotEmergencyAdmin);
        }
        env.storage().instance().set(&VaultKey::Paused, &false);
        env.storage().instance().remove(&VaultKey::PausedBy);
        events::unpaused(&env);
    }

    // ── Per-operation pause switches (#945) ───────────────────────────────────

    /// Pause deposits only, leaving withdrawals and claims unaffected.
    /// Auto-expires after PAUSE_MAX_DURATION_SECONDS.
    #[only_owner]
    pub fn pause_deposits(env: Env) {
        env.storage().instance().set(&VaultKey::DepositsPaused, &true);
        env.storage().instance().set(&VaultKey::DepositsPauseStart, &env.ledger().timestamp());
    }

    /// Lift the deposits pause before its natural expiry.
    #[only_owner]
    pub fn unpause_deposits(env: Env) {
        env.storage().instance().set(&VaultKey::DepositsPaused, &false);
    }

    /// Return whether deposits are currently paused (and the pause has not yet expired).
    pub fn is_deposits_paused(env: Env) -> bool {
        let paused: bool = env.storage().instance().get(&VaultKey::DepositsPaused).unwrap_or(false);
        paused && is_pause_active(&env, &VaultKey::DepositsPauseStart)
    }

    /// Pause withdrawals only, leaving deposits and claims unaffected.
    /// Auto-expires after PAUSE_MAX_DURATION_SECONDS.
    #[only_owner]
    pub fn pause_withdrawals(env: Env) {
        env.storage().instance().set(&VaultKey::WithdrawalsPaused, &true);
        env.storage().instance().set(&VaultKey::WithdrawalsPauseStart, &env.ledger().timestamp());
    }

    /// Lift the withdrawals pause before its natural expiry.
    #[only_owner]
    pub fn unpause_withdrawals(env: Env) {
        env.storage().instance().set(&VaultKey::WithdrawalsPaused, &false);
    }

    /// Return whether withdrawals are currently paused (and the pause has not yet expired).
    pub fn is_withdrawals_paused(env: Env) -> bool {
        let paused: bool = env.storage().instance().get(&VaultKey::WithdrawalsPaused).unwrap_or(false);
        paused && is_pause_active(&env, &VaultKey::WithdrawalsPauseStart)
    }

    // ── Storage compaction (#88) ───────────────────────────────────────────────

    /// Remove zero-value `ProjectInvestment` persistent storage entries. Admin-only.
    ///
    /// After a project fully repays, its investment counter drops to 0 but the storage
    /// slot remains. This function iterates projects 1..=`total_projects` and removes
    /// any zero entries, reducing ongoing rent costs.
    /// Returns the number of entries removed.
    #[only_owner]
    pub fn compact_storage(env: Env) -> u32 {
        require_current_state(&env);
        let registry_addr: Address = storage::read_registry(&env);
        let registry = registry_interface::Client::new(&env, &registry_addr);
        let total = registry.total_projects();

        if total > MAX_COMPACT_STORAGE_PROJECTS {
            panic_with_error!(&env, VaultError::CompactStorageLimitExceeded);
        }
        let mut removed: u32 = 0;
        for id in 1..=total {
            let key = VaultKey::ProjectInvestment(id);
            if env.storage().persistent().has(&key) {
                let val: i128 = env.storage().persistent().get(&key).unwrap_or(0);
                if val == 0 {
                    env.storage().persistent().remove(&key);
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Upgrade requires multisig approval when enabled (#708)
    pub fn upgrade(env: Env, new_wasm_hash: soroban_sdk::BytesN<32>, approvals: Vec<Address>) {
        require_admin_approval(&env, approvals);
        env.deployer().update_current_contract_wasm(new_wasm_hash);
    }
}
#[contractimpl(contracttrait)]
impl FungibleToken for InvestmentVault {
    type ContractType = Base;

    fn transfer(e: &Env, from: Address, to: MuxedAddress, amount: i128) {
        require_current_state(e);
        check_transfer_restrictions(e, &to.address());
        // #737 — checkpoint both sides' YieldDebt before the balance change
        // so the same yield cannot be claimed twice by moving shares to a
        // fresh address.
        settle_yield_debt_transfer(e, &from, &to.address());
        Base::transfer(e, &from, &to, amount);
        // #740 — Do NOT call lock_deposit on the recipient. Resetting the
        // lock on incoming transfers lets anyone block a holder's withdrawals
        // indefinitely by sending dust. The lock is only set on the account's
        // own deposits (see `deposit`).
    }

    // #739 — transfer_from must apply the same restrictions as transfer.
    fn transfer_from(e: &Env, spender: Address, from: Address, to: Address, amount: i128) {
        require_current_state(e);
        check_transfer_restrictions(e, &to);
        settle_yield_debt_transfer(e, &from, &to);
        Base::transfer_from(e, &spender, &from, &to, amount);
        // #740 — No lock_deposit on recipient (see transfer).
    }
}

#[contractimpl(contracttrait)]
impl FungibleBurnable for InvestmentVault {}

#[contractimpl(contracttrait)]
impl Ownable for InvestmentVault {
    /// Initiates a 2-step ownership transfer and emits a project-specific
    /// `OwnershipTransferred` event for auditing (#30).
    fn transfer_ownership(e: &Env, new_owner: Address, live_until_ledger: u32) {
        let old_owner =
            get_owner(e).unwrap_or_else(|| panic_with_error!(e, VaultError::OwnerNotSet));
        ownable_transfer_ownership(e, &new_owner, live_until_ledger);
        events::ownership_transferred(e, &old_owner, &new_owner);
    }
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod wasm_test;

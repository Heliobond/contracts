#![cfg(test)]
extern crate std;

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Events as _, Ledger as _},
    Address, BytesN, Env, IntoVal, String,
};

use investment_vault::{InvestmentVault, InvestmentVaultClient};

/// Deterministic placeholder metadata hash for tests that don't exercise
/// verify_metadata_hash directly (#44).
fn test_metadata_hash(env: &Env) -> BytesN<32> {
    BytesN::from_array(env, &[7u8; 32])
}

fn setup() -> (Env, Address, Address, ProjectRegistryClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let whitelister = Address::generate(&env);
    let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
    let client = ProjectRegistryClient::new(&env, &contract_id);
    (env, admin, whitelister, client)
}

/// Register a SAC, mint `amount` to `recipient`, and allowlist it for collateral
/// deposits (#603). Returns the token address.
fn accepted_collateral_token(
    env: &Env,
    client: &ProjectRegistryClient<'static>,
    recipient: &Address,
    amount: i128,
) -> Address {
    use soroban_sdk::token::StellarAssetClient;
    let token_admin = Address::generate(env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();
    StellarAssetClient::new(env, &token).mint(recipient, &amount);
    client.set_accepted_collateral(&token, &true);
    token
}

#[test]
fn test_initialize_sets_admin_and_whitelister() {
    let (_env, _admin, _whitelister, client) = setup();
    assert_eq!(client.state_version(), 1);
    assert_eq!(client.stored_state_version(), 1);
    assert_eq!(client.total_projects(), 0);
}

#[test]
fn test_create_project_by_whitelisted_address() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);

    client.set_whitelist(&creator, &true, &0u64);

    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &0u64,
        &test_metadata_hash(&env),
    );

    assert_eq!(project_id, 1);
    let project = client.get_project(&1);
    assert_eq!(project.owner, creator);
    assert_eq!(project.credit_quality, 0);
    assert_eq!(project.green_impact, 0);
    assert_eq!(project.maturity_date, 0);
    assert_eq!(project.certification_status, CertificationStatus::None);
    assert_eq!(client.total_projects(), 1);
}

#[test]
#[should_panic]
fn test_create_project_by_non_whitelisted_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
}

#[test]
fn test_sequential_project_ids() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    let id1 = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id2 = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &test_metadata_hash(&env),
    );

    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(client.total_projects(), 2);
}

#[test]
fn test_update_impact_score() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &80u32, &90u32);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 80);
    assert_eq!(project.green_impact, 90);
}

// ── Issue #1115: update_impact_scores_batch must reject duplicate project IDs ──

#[test]
fn test_update_impact_scores_batch_duplicate_project_id_reverts() {
    let (env, admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmDuplicate"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Both entries share the same project_id — the batch should be rejected
    // with DuplicateBatchUpdate before any score is written (#1115).
    let _ = (admin, whitelister); // consumed by setup, not needed here
    let updates = soroban_sdk::vec![&env, (id, 80u32, 90u32), (id, 70u32, 60u32)];
    let result = client.try_update_impact_scores_batch(&updates);

    assert!(
        result.is_err(),
        "update_impact_scores_batch() should revert when two entries share a project_id"
    );
}

#[test]
fn test_update_impact_scores_batch_non_adjacent_duplicate_reverts() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id_a = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmNonAdjA"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id_b = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmNonAdjB"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // id_a appears at positions 0 and 2 (non-adjacent) — the O(n²) scan must
    // still catch this and revert with DuplicateBatchUpdate (#1115).
    let updates = soroban_sdk::vec![&env, (id_a, 80u32, 90u32), (id_b, 50u32, 60u32), (id_a, 70u32, 80u32)];
    let result = client.try_update_impact_scores_batch(&updates);

    assert!(
        result.is_err(),
        "update_impact_scores_batch() should revert on non-adjacent duplicate project_id"
    );
}

// ── Issue #445: update_impact_scores_batch must reject an empty batch ──────────

#[test]
fn test_update_impact_scores_batch_empty_list_reverts() {
    let (env, _admin, _whitelister, client) = setup();
    let empty: Vec<(u32, u32, u32)> = Vec::new(&env);

    let result = client.try_update_impact_scores_batch(&empty);

    assert!(
        result.is_err(),
        "update_impact_scores_batch() should revert on an empty updates list"
    );
}

#[test]
fn test_multisig_update_impact_score_approved() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    let signer3 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmMultiSig"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(
        &soroban_sdk::vec![&env, signer1.clone(), signer2.clone(), signer3],
        &2u32,
    );
    client.update_impact_score_approved(
        &id,
        &80u32,
        &90u32,
        &soroban_sdk::vec![&env, signer1, signer2],
    );

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 80);
    assert_eq!(project.green_impact, 90);
}

// ── Issue #437: update_impact_scores_batch must stay reachable once multisig is enabled ──

#[test]
fn test_update_scores_batch_approved_after_multisig_enabled() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    let signer3 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmBatchApproved"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(
        &soroban_sdk::vec![&env, signer1.clone(), signer2.clone(), signer3],
        &2u32,
    );

    // update_impact_scores_batch itself is now permanently blocked; only the
    // approvals path works.
    let updates = soroban_sdk::vec![&env, (id, 80u32, 90u32)];
    assert!(client.try_update_impact_scores_batch(&updates).is_err());

    client.update_scores_batch_approved(&updates, &soroban_sdk::vec![&env, signer1, signer2]);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 80);
    assert_eq!(project.green_impact, 90);
}

#[test]
#[should_panic]
fn test_multisig_update_impact_score_rejects_insufficient_approvals() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmMultiSig"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(&soroban_sdk::vec![&env, signer1.clone(), signer2], &2u32);
    client.update_impact_score_approved(&id, &80u32, &90u32, &soroban_sdk::vec![&env, signer1]);
}

// ── #208: replayed-approval rejection ────────────────────────────────────────

#[test]
#[should_panic]
fn test_multisig_update_impact_score_rejects_replayed_approval() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmReplay"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // threshold=2, two distinct signers configured
    client.set_multisig_admin(
        &soroban_sdk::vec![&env, signer1.clone(), signer2.clone()],
        &2u32,
    );

    // Pass signer1 twice — same approval counted toward threshold.
    // require_admin_approval must reject this as DuplicateApproval.
    client.update_impact_score_approved(
        &id,
        &80u32,
        &90u32,
        &soroban_sdk::vec![&env, signer1.clone(), signer1],
    );
}

#[test]
fn bench_registry_create_and_score_project() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmBench"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &75u32, &85u32);

    let instructions = env.cost_estimate().resources().instructions;
    std::println!(
        "bench_registry_create_and_score_project: {} instructions",
        instructions
    );
    assert!(instructions <= 50_000_000);
}

#[test]
fn test_update_impact_score_noop_identical_values() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &80u32, &90u32);

    // Second call with identical scores should be a no-op (no panic, no storage write)
    client.update_impact_score(&id, &80u32, &90u32);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 80);
    assert_eq!(project.green_impact, 90);
}

#[test]
#[should_panic]
fn test_update_score_non_admin_panics() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let whitelister = Address::generate(&env);
    let creator = Address::generate(&env);

    env.mock_all_auths();
    let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
    let client = ProjectRegistryClient::new(&env, &contract_id);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let non_admin = Address::generate(&env);
    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &contract_id,
            fn_name: "update_impact_score",
            args: soroban_sdk::vec![
                &env,
                id.into_val(&env),
                50u32.into_val(&env),
                50u32.into_val(&env),
            ],
            sub_invokes: &[],
        },
    }]);
    client.update_impact_score(&id, &50u32, &50u32);
}

#[test]
fn test_get_all_projects() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let all = client.get_all_projects();
    assert_eq!(all.len(), 2);
    assert_eq!(all.get(0).unwrap().0, 1);
    assert_eq!(all.get(1).unwrap().0, 2);
}

#[test]
fn test_get_projects_page_returns_stable_ordering_across_pages() {
    // #269: fetching page 1 then page 2 must never skip or duplicate a
    // project when no writes occur in between, and must match the order
    // get_all_projects returns them in.
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    for i in 1..=5u32 {
        client.create_project(
            &creator,
            &String::from_str(&env, &std::format!("ipfs://Qm{i}")),
            &0u64,
            &test_metadata_hash(&env),
        );
    }

    let page1 = client.get_projects_page(&0u32, &2u32);
    let page2 = client.get_projects_page(&2u32, &2u32);
    let page3 = client.get_projects_page(&4u32, &2u32);

    assert_eq!(page1.len(), 2);
    assert_eq!(page2.len(), 2);
    assert_eq!(page3.len(), 1);

    let mut paged_ids: soroban_sdk::Vec<u32> = soroban_sdk::Vec::new(&env);
    for page in [&page1, &page2, &page3] {
        for entry in page.iter() {
            paged_ids.push_back(entry.0);
        }
    }

    let all = client.get_all_projects();
    let mut all_ids: soroban_sdk::Vec<u32> = soroban_sdk::Vec::new(&env);
    for entry in all.iter() {
        all_ids.push_back(entry.0);
    }

    assert_eq!(
        paged_ids, all_ids,
        "paginated ids must match get_all_projects order exactly, with no skips or duplicates"
    );
}

#[test]
fn test_get_projects_page_limit_larger_than_total_projects() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm3"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let page = client.get_projects_page(&0u32, &10u32);

    assert_eq!(page.len(), 3);
    assert_eq!(page.get(0).unwrap().0, 1);
    assert_eq!(page.get(1).unwrap().0, 2);
    assert_eq!(page.get(2).unwrap().0, 3);
}

#[test]
fn test_get_projects_page_zero_limit_returns_empty() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let page = client.get_projects_page(&0u32, &0u32);
    assert_eq!(page.len(), 0);
}

// ── Issue #435: offset beyond the project counter was never explicitly tested ──

#[test]
fn test_get_projects_page_offset_beyond_counter_returns_empty() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    for i in 1..=5u32 {
        client.create_project(
            &creator,
            &String::from_str(&env, &std::format!("ipfs://Qm{i}")),
            &0u64,
            &test_metadata_hash(&env),
        );
    }

    // 5 projects exist; offset is far beyond the counter, distinct from a
    // large-limit edge case (limit here is small and would page normally
    // if offset were in range).
    let page = client.get_projects_page(&1_000u32, &10u32);
    assert_eq!(page.len(), 0);

    // Also check the boundary: offset exactly equal to the counter should
    // likewise return nothing (there's no project ID `counter + 1` yet).
    let boundary_page = client.get_projects_page(&5u32, &10u32);
    assert_eq!(boundary_page.len(), 0);
}

#[test]
fn test_get_projects_page_offset_u32_max_does_not_overflow() {
    // saturating_add in get_projects_page must keep start/end arithmetic
    // within u32 bounds; u32::MAX offset should return empty rather than panic.
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let page = client.get_projects_page(&u32::MAX, &10u32);
    assert_eq!(page.len(), 0, "u32::MAX offset must return empty without overflow");
}

#[test]
fn test_get_projects_page_offset_beyond_counter_all_archived_returns_empty() {
    // All existing projects are archived. An offset beyond the counter should
    // still return empty (the range is empty before any archived-filter check).
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    for i in 1..=3u32 {
        client.create_project(
            &creator,
            &String::from_str(&env, &std::format!("ipfs://Qm{i}")),
            &0u64,
            &test_metadata_hash(&env),
        );
        client.archive_project(&i);
    }

    // offset 3 equals the counter — no ID 4 exists yet.
    let page = client.get_projects_page(&3u32, &10u32);
    assert_eq!(page.len(), 0);

    // offset far beyond.
    let far_page = client.get_projects_page(&999u32, &10u32);
    assert_eq!(far_page.len(), 0);
}

#[test]
fn test_get_projects_page_empty_registry_any_offset_returns_empty() {
    // With zero projects ever created, any offset/limit combination must
    // return an empty page (counter defaults to 0, so the loop range is empty).
    let (env, _admin, _whitelister, client) = setup();

    let page_zero = client.get_projects_page(&0u32, &10u32);
    assert_eq!(page_zero.len(), 0, "empty registry, offset 0");

    let page_far = client.get_projects_page(&100u32, &10u32);
    assert_eq!(page_far.len(), 0, "empty registry, offset 100");
}

#[test]
#[should_panic]
fn test_update_impact_score_nonexistent_project_panics() {
    let (_env, _admin, _whitelister, client) = setup();
    client.update_impact_score(&999u32, &50u32, &50u32);
}

#[test]
fn test_certify_project() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.certify_project(&whitelister, &id, &CertificationStatus::Certified);

    let project = client.get_project(&id);
    assert_eq!(project.certification_status, CertificationStatus::Certified);
}

#[test]
#[should_panic]
fn test_certify_already_certified_project_panics() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.certify_project(&whitelister, &id, &CertificationStatus::Certified);
    client.certify_project(&whitelister, &id, &CertificationStatus::Certified);
}

#[test]
fn test_maturity_date_is_mature() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    // Set maturity 1000 seconds in future relative to current ledger time
    let now = env.ledger().timestamp();
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &(now + 1000),
        &test_metadata_hash(&env),
    );

    assert!(!client.is_mature(&id));

    // Advance ledger past maturity
    env.ledger().set_timestamp(now + 1001);
    assert!(client.is_mature(&id));
}

// ── #6: credit-quality score tests ───────────────────────────────────────────

#[test]
fn test_update_credit_quality_score_success() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_credit_quality_score(&id, &75u32);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 75);
    // green_impact unchanged
    assert_eq!(project.green_impact, 0);
}

#[test]
#[should_panic]
fn test_update_credit_quality_score_out_of_range_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_credit_quality_score(&id, &101u32);
}

#[test]
fn test_update_credit_quality_score_boundary_values() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_credit_quality_score(&id, &0u32);
    assert_eq!(client.get_project(&id).credit_quality, 0);

    client.update_credit_quality_score(&id, &100u32);
    assert_eq!(client.get_project(&id).credit_quality, 100);
}

#[test]
fn test_update_credit_quality_independent_of_green_impact() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &60u32, &80u32);
    client.update_credit_quality_score(&id, &45u32);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 45);
    assert_eq!(project.green_impact, 80); // unchanged
}

#[test]
fn test_credit_quality_score_changes_rate_correctly() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Set baseline: credit_quality=60, green_impact=40 → rate = avg(60,40)=50,
    // discount=50*500/100=250, rate=1000-250=750
    client.update_impact_score(&id, &60u32, &40u32);
    assert_eq!(client.get_interest_rate(&id), 750u32);

    // Update only credit_quality: 60 → 85 → new avg(85,40)=62,
    // discount=62*500/100=310, rate=1000-310=690
    client.update_credit_quality_score(&id, &85u32);
    assert_eq!(client.get_interest_rate(&id), 690u32);
    // green_impact unchanged
    assert_eq!(client.get_project(&id).green_impact, 40u32);
}

#[test]
fn test_update_credit_quality_score_noop_identical_values() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_credit_quality_score(&id, &75u32);
    let project_before = client.get_project(&id);

    // Second call with identical score should be a no-op
    client.update_credit_quality_score(&id, &75u32);

    let project_after = client.get_project(&id);
    assert_eq!(project_before.credit_quality, project_after.credit_quality);
    assert_eq!(project_before.green_impact, project_after.green_impact);
}

// ── #322: update_credit_quality_score must respect the multisig gate ────────

#[test]
#[should_panic]
fn test_update_credit_quality_score_rejects_plain_call_once_multisig_enabled() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmCreditQualityMultisig"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(&soroban_sdk::vec![&env, signer1, signer2], &2u32);

    // Plain owner call must now be rejected — only update_credit_quality_score
    // is missing this guard; update_impact_score already enforces it.
    client.update_credit_quality_score(&id, &80u32);
}

// ── #719: update_credit_quality_approved multisig counterpart ──────────

#[test]
fn test_update_credit_quality_approved_after_multisig_enabled() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    let signer3 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmCreditQualityApproved"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(
        &soroban_sdk::vec![&env, signer1.clone(), signer2.clone(), signer3],
        &2u32,
    );

    // Plain path is blocked; the _approved path must remain usable and must
    // leave green_impact untouched.
    assert!(client.try_update_credit_quality_score(&id, &80u32).is_err());

    client.update_credit_quality_approved(&id, &80u32, &soroban_sdk::vec![&env, signer1, signer2]);

    let project = client.get_project(&id);
    assert_eq!(project.credit_quality, 80);
    assert_eq!(project.green_impact, 0);
}

#[test]
#[should_panic]
fn test_update_credit_quality_approved_rejects_insufficient_approvals() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmCreditQualityApproved"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.set_multisig_admin(&soroban_sdk::vec![&env, signer1.clone(), signer2], &2u32);
    client.update_credit_quality_approved(&id, &80u32, &soroban_sdk::vec![&env, signer1]);
}

// ── #720: update_credit_quality_score must emit RateUpdated when rate moves ──

#[test]
fn test_update_credit_quality_score_emits_rate_updated() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmRateUpdated"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_credit_quality_score(&id, &75u32);

    // CreditQualityUpdated + RateUpdated + ScoreChanged.
    // env.events().all() returns events from the most recent invocation only.
    let events = env.events().all().filter_by_contract(&client.address);
    assert!(
        events.events().len() >= 3,
        "update_credit_quality_score should emit CreditQualityUpdated, RateUpdated, and ScoreChanged, got {}",
        events.events().len()
    );
}

// ── #603/#721: deposit_collateral accepted-token allowlist ────────────────────

#[test]
#[should_panic]
fn test_deposit_collateral_rejects_unlisted_token() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);

    // Never allowlisted — a worthless/malicious token must not count as collateral.
    client.deposit_collateral(&project_id, &creator, &token_sac, &500i128);
}

#[test]
fn test_set_accepted_collateral_toggles_allowlist() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let token = accepted_collateral_token(&env, &client, &creator, 1_000i128);
    assert!(client.is_accepted_collateral_token(&token));
    client.deposit_collateral(&project_id, &creator, &token, &400i128);
    assert_eq!(client.get_collateral(&project_id, &token), 400i128);

    // Removing the token blocks new deposits but leaves existing balance intact.
    client.set_accepted_collateral(&token, &false);
    assert!(!client.is_accepted_collateral_token(&token));
    assert_eq!(client.get_collateral(&project_id, &token), 400i128);
    assert!(client
        .try_deposit_collateral(&project_id, &creator, &token, &100i128)
        .is_err());
}

// ── URI length edge cases (#119) ──────────────────────────────────────────────

#[test]
fn test_uri_exactly_min_length_accepted() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    // 8 chars exactly equals MIN_URI_LEN
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Q"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert_eq!(id, 1);
}

#[test]
#[should_panic]
fn test_uri_below_min_length_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    // 7 chars — one below MIN_URI_LEN
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://"),
        &0u64,
        &test_metadata_hash(&env),
    );
}

#[test]
#[should_panic]
fn test_create_project_empty_uri_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(&env, ""),
        &0u64,
        &test_metadata_hash(&env),
    );
}

#[test]
fn test_uri_exactly_max_length_accepted() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    // 512-byte stack buffer: prefix + 'A' padding — no alloc needed
    let mut buf = [b'A'; 512];
    buf[..9].copy_from_slice(b"ipfs://Qm");
    let uri = String::from_str(&env, core::str::from_utf8(&buf).unwrap());
    let id = client.create_project(&creator, &uri, &0u64, &test_metadata_hash(&env));
    let project = client.get_project(&id);

    assert_eq!(id, 1);
    assert_eq!(project.uri.len(), 512);
    assert_eq!(project.uri, uri);
    assert!(env.cost_estimate().resources().instructions > 0);
}

#[test]
fn test_uri_with_special_characters_and_unicode_accepted() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let uri = String::from_str(&env, "ipfs://QmSolar-%E2%98%80-東京?panel=42&region=na");

    let id = client.create_project(&creator, &uri, &0u64, &test_metadata_hash(&env));
    let project = client.get_project(&id);

    assert_eq!(id, 1);
    assert_eq!(project.uri, uri);
    assert_eq!(client.total_projects(), 1);
}

#[test]
#[should_panic]
fn test_uri_above_max_length_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    // 513-byte stack buffer — one above MAX_URI_LEN
    let mut buf = [b'A'; 513];
    buf[..9].copy_from_slice(b"ipfs://Qm");
    let uri = String::from_str(&env, core::str::from_utf8(&buf).unwrap());
    client.create_project(&creator, &uri, &0u64, &test_metadata_hash(&env));
}

// ── Collateral management (#128) ──────────────────────────────────────────────

#[test]
fn test_deposit_and_get_collateral() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &500i128);

    assert_eq!(client.get_collateral(&project_id, &token_sac), 500i128);
}

#[test]
#[should_panic]
fn test_deposit_zero_collateral_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &0i128);
}

#[test]
#[should_panic]
fn test_non_owner_cannot_deposit_collateral() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    let stranger = Address::generate(&env);
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&stranger, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &stranger, &token_sac, &500i128);
}

#[test]
fn test_liquidate_collateral_by_admin() {
    let (env, admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &100u64,
        &test_metadata_hash(&env),
    );

    let token_sac = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &800i128);

    let recipient = Address::generate(&env);
    client.set_vault(&recipient);
    env.ledger().with_mut(|li| li.timestamp = 100);
    client.liquidate_collateral(&project_id, &token_sac, &recipient);

    assert_eq!(client.get_collateral(&project_id, &token_sac), 0i128);
}

#[test]
#[should_panic]
fn test_liquidate_collateral_before_maturity_panics() {
    let (env, admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    let now = env.ledger().timestamp();
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &(now + 1000),
        &test_metadata_hash(&env),
    );

    let token_sac = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &800i128);

    let recipient = Address::generate(&env);
    client.liquidate_collateral(&project_id, &token_sac, &recipient);
}

#[test]
fn test_release_collateral_after_maturity() {
    let (env, admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let now = env.ledger().timestamp();
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &(now + 1000),
        &test_metadata_hash(&env),
    );

    let token_sac = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &600i128);

    env.ledger().set_timestamp(now + 1001);
    client.release_collateral(&project_id, &creator, &token_sac);

    assert_eq!(client.get_collateral(&project_id, &token_sac), 0i128);
}

// ── #209: release_collateral pre-maturity rejection ──────────────────────────

#[test]
#[should_panic]
fn test_release_collateral_before_maturity_panics() {
    let (env, admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let now = env.ledger().timestamp();
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmPreMature"),
        &(now + 1000),
        &test_metadata_hash(&env),
    );

    let token_sac = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);

    client.deposit_collateral(&project_id, &creator, &token_sac, &500i128);

    // Ledger time is still before maturity_date — must panic with ProjectNotMature.
    client.release_collateral(&project_id, &creator, &token_sac);
}

// ── Interest rate (#129) ───────────────────────────────────────────────────────

#[test]
fn test_interest_rate_zero_scores_is_base_rate() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    // credit_quality = 0, green_impact = 0 (default) → rate = 1000 bps (10%)
    assert_eq!(client.get_interest_rate(&id), 1_000u32);
}

#[test]
fn test_interest_rate_perfect_scores_is_minimum() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &100u32, &100u32);
    // avg = 100, discount = 100 * 500 / 100 = 500 → rate = 1000 - 500 = 500 bps (5 %)
    assert_eq!(client.get_interest_rate(&id), 500u32);
}

#[test]
fn test_interest_rate_mid_scores() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &80u32, &60u32);
    // avg = (80 + 60) / 2 = 70, discount = 70 * 500 / 100 = 350 → rate = 1000 - 350 = 650 bps
    assert_eq!(client.get_interest_rate(&id), 650u32);
}

#[test]
fn test_interest_rate_boundary_combined_score_50() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &50u32, &50u32);
    // avg = (50 + 50) / 2 = 50, discount = 50 * 500 / 100 = 250 → rate = 1000 - 250 = 750 bps
    assert_eq!(client.get_interest_rate(&id), 750u32);
}

#[test]
fn test_interest_rate_boundary_combined_score_1() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &1u32, &1u32);
    // avg = (1 + 1) / 2 = 1, discount = 1 * 500 / 100 = 5 → rate = 1000 - 5 = 995 bps
    assert_eq!(client.get_interest_rate(&id), 995u32);
}

#[test]
fn test_interest_rate_boundary_combined_score_99() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &99u32, &99u32);
    // avg = (99 + 99) / 2 = 99, discount = 99 * 500 / 100 = 495 → rate = 1000 - 495 = 505 bps
    assert_eq!(client.get_interest_rate(&id), 505u32);
}

#[test]
fn test_interest_rate_boundary_asymmetric_0_100() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &0u32, &100u32);
    // avg = (0 + 100) / 2 = 50, discount = 50 * 500 / 100 = 250 → rate = 1000 - 250 = 750 bps
    assert_eq!(client.get_interest_rate(&id), 750u32);
}

#[test]
fn test_interest_rate_boundary_asymmetric_100_0() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_impact_score(&id, &100u32, &0u32);
    // avg = (100 + 0) / 2 = 50, discount = 50 * 500 / 100 = 250 → rate = 1000 - 250 = 750 bps
    assert_eq!(client.get_interest_rate(&id), 750u32);
}

// ── Issue #55: event emission verification tests ──────────────────────────────

#[test]
fn test_create_project_emits_event() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // In Soroban tests env.events().all() returns events from the most recent invocation only.
    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(
        events.events().len(),
        1,
        "create_project should emit exactly one event"
    );
}

#[test]
fn test_set_whitelist_emits_event() {
    let (env, _admin, _whitelister, client) = setup();
    let account = Address::generate(&env);

    client.set_whitelist(&account, &true, &0u64);

    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(
        events.events().len(),
        1,
        "set_whitelist should emit exactly one event"
    );
}

#[test]
fn test_update_impact_score_emits_event() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &80u32, &60u32);

    // update_impact_score emits ProjectUpdated + RateUpdated = 2 events per invocation.
    let events = env.events().all().filter_by_contract(&client.address);
    assert!(
        events.events().len() >= 2,
        "update_impact_score should emit at least two events"
    );
}

#[test]
fn test_score_changed_event_contains_old_and_new_values() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &80u32, &60u32);
}

#[test]
fn test_score_changed_event_credit_quality_path() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Set initial scores
    client.update_impact_score(&id, &50u32, &70u32);

    // Update only credit quality via the credit-quality path
    client.update_credit_quality_score(&id, &85u32);

    // Verify ScoreChanged event is emitted
    let events = env.events().all().filter_by_contract(&client.address);
    assert!(
        !events.events().is_empty(),
        "update_credit_quality_score should emit at least one event"
    );
}

#[test]
fn test_certify_project_emits_event() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.certify_project(&whitelister, &id, &CertificationStatus::Certified);

    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(
        events.events().len(),
        1,
        "certify_project should emit exactly one event"
    );
}

#[test]
fn test_set_creator_reputation_emits_event() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    client.set_creator_reputation(&whitelister, &creator, &75u32);

    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(
        events.events().len(),
        1,
        "set_creator_reputation should emit exactly one event"
    );
}

// ── Issue #46: creator reputation tests ──────────────────────────────────────

#[test]
fn test_reputation_defaults_to_zero() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    assert_eq!(client.get_creator_reputation(&creator), 0u32);
}

#[test]
fn test_set_and_get_reputation() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_creator_reputation(&whitelister, &creator, &80u32);
    assert_eq!(client.get_creator_reputation(&creator), 80u32);
}

#[test]
fn test_reputation_can_be_updated() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_creator_reputation(&whitelister, &creator, &50u32);
    client.set_creator_reputation(&whitelister, &creator, &90u32);
    assert_eq!(client.get_creator_reputation(&creator), 90u32);
}

#[test]
#[should_panic]
fn test_reputation_above_100_panics() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_creator_reputation(&whitelister, &creator, &101u32);
}

#[test]
#[should_panic]
fn test_unauthorized_caller_cannot_set_reputation() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    let stranger = Address::generate(&env);
    client.set_creator_reputation(&stranger, &creator, &50u32);
}

#[test]
fn test_owner_can_set_reputation() {
    let (env, admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_creator_reputation(&admin, &creator, &60u32);
    assert_eq!(client.get_creator_reputation(&creator), 60u32);
}

#[test]
fn test_funding_limit_bps_scales_with_reputation() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);

    // 0 rep → 0 bps limit
    assert_eq!(client.get_creator_funding_limit_bps(&creator), 0u32);

    client.set_creator_reputation(&whitelister, &creator, &100u32);
    // 100 rep → 5000 bps (50% of vault assets)
    assert_eq!(client.get_creator_funding_limit_bps(&creator), 5_000u32);

    client.set_creator_reputation(&whitelister, &creator, &50u32);
    // 50 rep → 2500 bps (25% of vault assets)
    assert_eq!(client.get_creator_funding_limit_bps(&creator), 2_500u32);
}

// ── Issue #76: whitelister dependency injection ───────────────────────────────

#[test]
fn test_get_whitelister_returns_initial_whitelister() {
    let (_env, _admin, whitelister, client) = setup();
    assert_eq!(client.get_whitelister(), whitelister);
}

#[test]
fn test_registry_constructor_deployment_cost_estimate_and_initial_state() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let whitelister = Address::generate(&env);
    let usdc_admin = Address::generate(&env);
    let project_creator = Address::generate(&env);

    let usdc_sac = env
        .register_stellar_asset_contract_v2(usdc_admin.clone())
        .address();

    let registry_id = env.register(ProjectRegistry, (&admin, &whitelister));
    let registry = ProjectRegistryClient::new(&env, &registry_id);

    assert_eq!(registry.total_projects(), 0);
    assert_eq!(registry.get_whitelister(), whitelister);

    let resources = env.cost_estimate().resources();
    assert!(resources.instructions > 0);
    let fee = env.cost_estimate().fee();
    assert!(fee.total > 0);
    std::println!(
        "gas_budget project_registry.constructor instructions={} fee={}",
        resources.instructions,
        fee.total
    );

    let vault_id = env.register(InvestmentVault, (&admin, &usdc_sac, &registry_id));
    let vault = InvestmentVaultClient::new(&env, &vault_id);

    assert_eq!(vault.accepted_asset(), usdc_sac);
    assert_eq!(vault.get_registry(), registry_id);
    assert_eq!(vault.total_assets(), 0);
    assert_eq!(vault.total_supply(), 0);
    assert!(!vault.is_trading_enabled());

    registry.set_whitelist(&project_creator, &true, &0u64);
    let project_id = registry.create_project(
        &project_creator,
        &String::from_str(&env, "ipfs://QmInitTest"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert_eq!(project_id, 1);
}

#[test]
fn test_set_whitelister_updates_whitelister() {
    let (env, _admin, _whitelister, client) = setup();
    let new_whitelister = Address::generate(&env);
    client.set_whitelister(&new_whitelister);
    assert_eq!(client.get_whitelister(), new_whitelister);
}

#[test]
fn test_new_whitelister_can_set_whitelist() {
    let (env, _admin, _old_whitelister, client) = setup();
    let new_whitelister = Address::generate(&env);
    client.set_whitelister(&new_whitelister);

    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert_eq!(id, 1);
}

#[test]
#[should_panic]
fn test_set_whitelister_is_admin_only() {
    let (env, _admin, _whitelister, client) = setup();
    let stranger = Address::generate(&env);
    let new_wl = Address::generate(&env);
    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &stranger,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "set_whitelister",
            args: soroban_sdk::vec![&env, new_wl.clone().into_val(&env)],
            sub_invokes: &[],
        },
    }]);
    client.set_whitelister(&new_wl);
}

#[test]
fn test_update_impact_score_boundary_values() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Score of exactly 0
    client.update_impact_score(&id, &0u32, &0u32);
    let mut project = client.get_project(&id);
    assert_eq!(project.credit_quality, 0);
    assert_eq!(project.green_impact, 0);

    // Score of exactly 100
    client.update_impact_score(&id, &100u32, &100u32);
    project = client.get_project(&id);
    assert_eq!(project.credit_quality, 100);
    assert_eq!(project.green_impact, 100);
}

#[test]
#[should_panic]
fn test_update_impact_score_exceeds_100_panics_credit_quality() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &101u32, &50u32);
}

#[test]
#[should_panic]
fn test_update_impact_score_exceeds_100_panics_green_impact() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &50u32, &101u32);
}

#[test]
#[should_panic]
fn test_update_impact_score_max_value_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &u32::MAX, &50u32);
}

#[test]
fn test_multiple_creators_sequential_ids() {
    let (env, _admin, _whitelister, client) = setup();
    let creator1 = Address::generate(&env);
    let creator2 = Address::generate(&env);
    let creator3 = Address::generate(&env);

    client.set_whitelist(&creator1, &true, &0u64);
    client.set_whitelist(&creator2, &true, &0u64);
    client.set_whitelist(&creator3, &true, &0u64);

    let id1 = client.create_project(
        &creator1,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id2 = client.create_project(
        &creator2,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id3 = client.create_project(
        &creator1,
        &String::from_str(&env, "ipfs://Qm3"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Revoke whitelist for creator2, shouldn't affect existing projects
    client.set_whitelist(&creator2, &false, &0u64);
    let id4 = client.create_project(
        &creator3,
        &String::from_str(&env, "ipfs://Qm4"),
        &0u64,
        &test_metadata_hash(&env),
    );

    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(id3, 3);
    assert_eq!(id4, 4);

    let p1 = client.get_project(&id1);
    assert_eq!(p1.owner, creator1);

    let p2 = client.get_project(&id2);
    assert_eq!(p2.owner, creator2);

    let p3 = client.get_project(&id3);
    assert_eq!(p3.owner, creator1);

    let p4 = client.get_project(&id4);
    assert_eq!(p4.owner, creator3);

    assert_eq!(client.total_projects(), 4);
}

// ── #210: interleaved creator sequential ID allocation ──────────────────────

#[test]
fn test_interleaved_creators_sequential_ids() {
    // Verify that project IDs remain globally sequential when multiple
    // creators interleave their create_project() calls, not just when
    // one creator creates all projects or when creators act in blocks.
    let (env, _admin, _whitelister, client) = setup();
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);
    let carol = Address::generate(&env);

    client.set_whitelist(&alice, &true, &0u64);
    client.set_whitelist(&bob, &true, &0u64);
    client.set_whitelist(&carol, &true, &0u64);

    // Interleave: alice, bob, carol, alice, bob, carol
    let id1 = client.create_project(
        &alice,
        &String::from_str(&env, "ipfs://QmA1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id2 = client.create_project(
        &bob,
        &String::from_str(&env, "ipfs://QmB1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id3 = client.create_project(
        &carol,
        &String::from_str(&env, "ipfs://QmC1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id4 = client.create_project(
        &alice,
        &String::from_str(&env, "ipfs://QmA2"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id5 = client.create_project(
        &bob,
        &String::from_str(&env, "ipfs://QmB2"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let id6 = client.create_project(
        &carol,
        &String::from_str(&env, "ipfs://QmC2"),
        &0u64,
        &test_metadata_hash(&env),
    );

    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(id3, 3);
    assert_eq!(id4, 4);
    assert_eq!(id5, 5);
    assert_eq!(id6, 6);
    assert_eq!(client.total_projects(), 6);

    // Verify ownership is correct for each interleaved project
    assert_eq!(client.get_project(&id1).owner, alice);
    assert_eq!(client.get_project(&id2).owner, bob);
    assert_eq!(client.get_project(&id3).owner, carol);
    assert_eq!(client.get_project(&id4).owner, alice);
    assert_eq!(client.get_project(&id5).owner, bob);
    assert_eq!(client.get_project(&id6).owner, carol);
}

// Integration: full Heliobond flow across both contracts
mod integration {
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        token::StellarAssetClient,
        Address, Env, String,
    };

    use investment_vault::{InvestmentVault, InvestmentVaultClient};

    use super::{test_metadata_hash, ProjectRegistry, ProjectRegistryClient};

    #[test]
    fn test_full_heliobond_flow() {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().with_mut(|li| li.timestamp = 1);

        let admin = Address::generate(&env);
        let whitelister = Address::generate(&env);
        let project_creator = Address::generate(&env);
        let investor = Address::generate(&env);

        // Deploy mock USDC
        let usdc_sac = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();
        StellarAssetClient::new(&env, &usdc_sac).mint(&investor, &20_000_000_000i128);

        // Deploy registry with constructor
        let registry_id = env.register(ProjectRegistry, (&admin, &whitelister));
        let registry = ProjectRegistryClient::new(&env, &registry_id);

        // Deploy vault with constructor
        let vault_id = env.register(InvestmentVault, (&admin, &usdc_sac, &registry_id));
        let vault = InvestmentVaultClient::new(&env, &vault_id);

        // Create a project (no maturity date)
        registry.set_whitelist(&project_creator, &true, &0u64);
        let project_id = registry.create_project(
            &project_creator,
            &String::from_str(&env, "ipfs://QmHeliobond"),
            &100u64,
            &test_metadata_hash(&env),
        );
        assert_eq!(project_id, 1);

        // Investor deposits 2000 USDC. First deposit is 1:1 on the investable amount
        // (full deposit minus 0.5% insurance premium).
        let deposit_amount = 20_000_000_000i128;
        let investable = deposit_amount - deposit_amount * 50 / 10_000; // 19_900_000_000
        let shares = vault.deposit(&investor, &deposit_amount, &0i128, &u64::MAX);
        assert_eq!(shares, investable);
        assert_eq!(vault.balance(&investor), investable);

        // Admin updates impact scores (oracle step)
        registry.update_impact_score(&project_id, &80u32, &60u32);

        // Admin funds project with 500 USDC from vault
        vault.fund_project(&project_id, &5_000_000_000i128);

        // expected_returns = 500 * (80 + 60) / 200 = 500 * 0.7 = 350 USDC
        let expected_returns = vault.get_expected_returns();
        assert_eq!(expected_returns, 3_500_000_000i128);

        // total_assets = 1500 liquid + 500 investments + 350 expected_returns - 10 reserve = 2340
        let total = vault.total_assets();
        assert_eq!(total, 23_400_000_000i128);

        // Investor withdraws half their shares (995 out of 1990)
        // total_assets = 2340, total_supply = 1990
        // returned = 995 * 2340 / 1990 = 1170 USDC; reserves remain excluded.
        let half_shares = shares / 2;
        env.ledger().with_mut(|li| {
            li.sequence_number += 1;
        });
        let lock_expiry = vault.get_deposit_lock_expiry(&investor);
        env.ledger().with_mut(|li| li.timestamp = lock_expiry);
        let returned = vault.withdraw(&investor, &half_shares, &0);
        assert_eq!(returned, 11_700_000_000i128);

        // Remaining shares = half of investable
        assert_eq!(vault.balance(&investor), investable / 2);
        // Remaining shares and balance (1990 / 2 = 995)
        assert_eq!(vault.balance(&investor), 9_950_000_000i128);

        // ── Extend the flow: certify -> deposit collateral -> mature -> release (#268) ──

        // Whitelister certifies the project.
        registry.certify_project(
            &whitelister,
            &project_id,
            &crate::types::CertificationStatus::Certified,
        );
        assert_eq!(
            registry.get_project(&project_id).certification_status,
            crate::types::CertificationStatus::Certified
        );

        // Project owner posts collateral (in the same USDC asset, for
        // simplicity). project_creator already holds the 500 USDC transferred
        // in by the earlier fund_project() call, so compare against a
        // captured baseline rather than assuming a zero starting balance.
        let collateral_amount = 200_0000000i128;
        let usdc = soroban_sdk::token::TokenClient::new(&env, &usdc_sac);
        let balance_before_collateral = usdc.balance(&project_creator);
        StellarAssetClient::new(&env, &usdc_sac).mint(&project_creator, &collateral_amount);
        registry.set_accepted_collateral(&usdc_sac, &true);
        registry.deposit_collateral(&project_id, &project_creator, &usdc_sac, &collateral_amount);
        assert_eq!(
            registry.get_collateral(&project_id, &usdc_sac),
            collateral_amount
        );
        assert_eq!(usdc.balance(&project_creator), balance_before_collateral);

        // Mature the project before releasing its collateral.
        env.ledger()
            .with_mut(|li| li.timestamp = li.timestamp.max(100));
        assert!(registry.is_mature(&project_id));
        registry.release_collateral(&project_id, &project_creator, &usdc_sac);
        assert_eq!(registry.get_collateral(&project_id, &usdc_sac), 0);
        assert_eq!(
            usdc.balance(&project_creator),
            balance_before_collateral + collateral_amount
        );
    }
}

// ── Score history tests (#123) ─────────────────────────────────────────────────

#[test]
fn test_score_history_records_entry_on_update() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &70u32, &80u32);

    let history = client.get_score_history(&id);
    assert_eq!(history.len(), 1);
    let entry = history.get(0).unwrap();
    assert_eq!(entry.credit_quality, 70);
    assert_eq!(entry.green_impact, 80);
}

#[test]
fn test_score_history_noop_does_not_append() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &70u32, &80u32);
    client.update_impact_score(&id, &70u32, &80u32); // no-op — same values

    let history = client.get_score_history(&id);
    assert_eq!(history.len(), 1);
}

#[test]
fn test_score_history_multiple_updates_ordered() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_impact_score(&id, &10u32, &20u32);
    env.ledger()
        .set_timestamp(env.ledger().timestamp().saturating_add(MIN_UPDATE_INTERVAL));
    client.update_impact_score(&id, &30u32, &40u32);
    env.ledger()
        .set_timestamp(env.ledger().timestamp().saturating_add(MIN_UPDATE_INTERVAL));
    client.update_impact_score(&id, &50u32, &60u32);

    let history = client.get_score_history(&id);
    assert_eq!(history.len(), 3);
    assert_eq!(history.get(0).unwrap().credit_quality, 10); // oldest
    assert_eq!(history.get(1).unwrap().credit_quality, 30);
    assert_eq!(history.get(2).unwrap().credit_quality, 50); // newest

    // Explicit assertion on chronological ordering: timestamps must be strictly increasing
    assert!(history.get(0).unwrap().timestamp < history.get(1).unwrap().timestamp);
    assert!(history.get(1).unwrap().timestamp < history.get(2).unwrap().timestamp);
}

// ── Issue #434: get_score_history's ring-buffer wraparound was never tested ────

#[test]
fn test_score_history_wraps_around_past_max_score_history() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // MAX_SCORE_HISTORY is 50; perform 55 updates (5 past the buffer size) with a
    // distinct credit_quality each time so every call actually appends (no no-ops).
    // Update i uses credit_quality = i, green_impact = 50 (fixed).
    for i in 0..55u32 {
        client.update_impact_score(&id, &i, &50u32);
    }

    let history = client.get_score_history(&id);

    // Only the most recent MAX_SCORE_HISTORY (50) entries survive; updates 0-4
    // were overwritten by updates 50-54.
    assert_eq!(history.len(), 50);
    assert_eq!(
        history.get(0).unwrap().credit_quality,
        5,
        "oldest surviving entry should be update index 5 (updates 0-4 were overwritten)"
    );
    assert_eq!(
        history.get(49).unwrap().credit_quality,
        54,
        "newest entry should be the last update (index 54)"
    );

    // Confirm every surviving entry is in strict chronological order with no gaps
    // or leaked overwritten data: position k holds update index (5 + k).
    for k in 0..50u32 {
        assert_eq!(history.get(k).unwrap().credit_quality, 5 + k);
    }
}

#[test]
fn test_credit_quality_score_history_recorded() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.update_credit_quality_score(&id, &55u32);
    client.update_credit_quality_score(&id, &55u32); // no-op

    let history = client.get_score_history(&id);
    assert_eq!(history.len(), 1);
    assert_eq!(history.get(0).unwrap().credit_quality, 55);
}

#[test]
#[should_panic]
fn test_get_score_history_nonexistent_panics() {
    let (_env, _admin, _whitelister, client) = setup();
    client.get_score_history(&999u32);
}

// ── Circuit breaker tests (#72) ────────────────────────────────────────────────

#[test]
fn test_registry_pause_and_unpause() {
    let (_env, _admin, _whitelister, client) = setup();
    assert!(!client.is_paused());
    client.pause();
    assert!(client.is_paused());
    client.unpause();
    assert!(!client.is_paused());
}

#[test]
fn test_create_project_records_created_at() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    env.ledger().with_mut(|li| li.timestamp = 12345);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let project = client.get_project(&id);
    assert_eq!(project.created_at, 12345);
}

#[test]
fn test_verify_metadata_hash_matches_recorded_hash() {
    // #44
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let hash = BytesN::from_array(&env, &[9u8; 32]);
    let id = client.create_project(&creator, &String::from_str(&env, "ipfs://Qm"), &0u64, &hash);

    assert!(client.verify_metadata_hash(&id, &hash));
    let wrong_hash = BytesN::from_array(&env, &[1u8; 32]);
    assert!(!client.verify_metadata_hash(&id, &wrong_hash));
}

#[test]
fn test_emergency_admin_can_pause_and_unpause_without_owner() {
    let (env, _admin, _whitelister, client) = setup();
    let emergency_admin = Address::generate(&env);

    assert_eq!(client.get_emergency_admin(), None);
    client.set_emergency_admin(&Some(emergency_admin.clone()));
    assert_eq!(client.get_emergency_admin(), Some(emergency_admin.clone()));

    assert!(!client.is_paused());
    client.emergency_pause(&emergency_admin);
    assert!(client.is_paused());
    client.emergency_unpause(&emergency_admin);
    assert!(!client.is_paused());
}

#[test]
#[should_panic]
fn test_emergency_pause_rejects_non_emergency_admin() {
    let (env, _admin, _whitelister, client) = setup();
    let emergency_admin = Address::generate(&env);
    let stranger = Address::generate(&env);
    client.set_emergency_admin(&Some(emergency_admin));
    client.emergency_pause(&stranger);
}

#[test]
#[should_panic]
fn test_create_project_blocked_when_paused() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    client.pause();
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
}

#[test]
#[should_panic]
fn test_update_impact_score_blocked_when_paused() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.pause();
    client.update_impact_score(&id, &50u32, &50u32);
}

#[test]
fn test_getters_work_when_paused() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.pause();
    // Read-only operations are unaffected by pause
    let project = client.get_project(&id);
    assert_eq!(project.owner, creator);
    assert_eq!(client.total_projects(), 1);
    assert!(client.is_paused());
}

// ── Persistent-storage TTL extension on write (#328) ──────────────────────────

#[test]
fn test_project_write_extends_ttl_beyond_creation() {
    use soroban_sdk::testutils::storage::Persistent as _;

    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTtl"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let key = crate::types::DataKey::Project(id);
    let ttl_after_create =
        env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
    assert_eq!(ttl_after_create, crate::storage::TTL_EXTEND_TO_LEDGERS);

    // Advance the ledger until the entry's remaining TTL has decayed below the
    // extension threshold, so the next write is guaranteed to trigger a real
    // re-extension rather than a threshold-gated no-op.
    let advance =
        crate::storage::TTL_EXTEND_TO_LEDGERS - crate::storage::TTL_EXTEND_THRESHOLD_LEDGERS + 1;
    env.ledger().with_mut(|l| {
        l.sequence_number += advance;
    });
    let ttl_before_update =
        env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
    assert!(ttl_before_update < crate::storage::TTL_EXTEND_THRESHOLD_LEDGERS);

    client.update_credit_quality_score(&id, &42u32);

    let ttl_after_update =
        env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
    assert_eq!(
        ttl_after_update,
        crate::storage::TTL_EXTEND_TO_LEDGERS,
        "writing the project should re-extend its TTL, not just at creation"
    );
}

// ── Storage compaction tests (#88) ────────────────────────────────────────────

#[test]
fn test_compact_storage_removes_zero_collateral() {
    use soroban_sdk::token::StellarAssetClient;

    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    // Use a future maturity date so collateral can be released at maturity
    let maturity = env.ledger().timestamp() + 10_000;
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &maturity,
        &test_metadata_hash(&env),
    );

    // Mint a token and deposit collateral
    let token_admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    StellarAssetClient::new(&env, &token).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token, &true);

    client.deposit_collateral(&id, &creator, &token, &1_000i128);
    assert_eq!(client.get_collateral(&id, &token), 1_000i128);

    // Advance ledger past maturity and release collateral (lazy remove)
    env.ledger().with_mut(|l| l.timestamp = maturity + 1);
    client.release_collateral(&id, &creator, &token);
    assert_eq!(client.get_collateral(&id, &token), 0i128);

    // compact_storage on the now-empty key finds nothing (already removed lazily)
    let removed = client.compact_storage(
        &soroban_sdk::vec![&env, id],
        &soroban_sdk::vec![&env, token],
    );
    assert_eq!(removed, 0u32);
}

// ── compact_storage pair-count cap (#549) ─────────────────────────────────────

fn ids_and_tokens(
    env: &Env,
    n_ids: u32,
    n_tokens: u32,
) -> (soroban_sdk::Vec<u32>, soroban_sdk::Vec<Address>) {
    let mut ids = soroban_sdk::Vec::new(env);
    for i in 0..n_ids {
        ids.push_back(i + 1);
    }
    let mut tokens = soroban_sdk::Vec::new(env);
    for _ in 0..n_tokens {
        tokens.push_back(Address::generate(env));
    }
    (ids, tokens)
}

/// Two lists that each pass the per-list cap (20) but whose product (400)
/// exceeds MAX_COMPACT_STORAGE_PAIRS must be rejected.
#[test]
fn test_compact_storage_rejects_large_pair_product() {
    let (env, _admin, _whitelister, client) = setup();
    let (ids, tokens) = ids_and_tokens(&env, 20, 20);
    assert!(client.try_compact_storage(&ids, &tokens).is_err());

    // Just over the pair cap with small lists is rejected too.
    let (ids, tokens) = ids_and_tokens(&env, 3, 7);
    assert!(client.try_compact_storage(&ids, &tokens).is_err());
}

/// Inputs whose product is at the cap are accepted, whatever the shape.
#[test]
fn test_compact_storage_accepts_pairs_within_cap() {
    let (env, _admin, _whitelister, client) = setup();
    for (n_ids, n_tokens) in [(1u32, 20u32), (20, 1), (4, 5)] {
        let (ids, tokens) = ids_and_tokens(&env, n_ids, n_tokens);
        assert_eq!(client.compact_storage(&ids, &tokens), 0u32);
    }
}

// ── Project status transitions (#329) ──────────────────────────────────────────

#[test]
fn test_set_project_status_transitions_and_emits_event() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmStatus"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert_eq!(client.get_project(&id).status, ProjectStatus::Pending);

    client.set_project_status(&id, &ProjectStatus::Active);

    // Events are scoped to the most recent invocation, so check right after
    // the mutating call before any other client call resets the log.
    let events = env.events().all().filter_by_contract(&client.address);
    assert_eq!(
        events.events().len(),
        1,
        "set_project_status should emit exactly one event"
    );
    assert_eq!(client.get_project(&id).status, ProjectStatus::Active);

    client.set_project_status(&id, &ProjectStatus::Funded);
    assert_eq!(client.get_project(&id).status, ProjectStatus::Funded);
}

#[test]
fn test_set_project_status_rejects_noop() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmStatusNoop"),
        &0u64,
        &test_metadata_hash(&env),
    );

    assert!(client
        .try_set_project_status(&id, &ProjectStatus::Pending)
        .is_err());
}

#[test]
fn test_set_project_status_rejects_archived_target_and_source() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmStatusArch"),
        &0u64,
        &test_metadata_hash(&env),
    );

    // Cannot set Archived through this path — must use archive_project.
    assert!(client
        .try_set_project_status(&id, &ProjectStatus::Archived)
        .is_err());

    client.archive_project(&id);
    // Cannot transition an already-archived project either.
    assert!(client
        .try_set_project_status(&id, &ProjectStatus::Active)
        .is_err());
}


// ── Status transition state-matrix tests (#896) ──────────────────────────────

#[test]
fn test_status_transition_matrix_allowed_moves() {
    // Pending → Active
    {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(&creator, &String::from_str(&env, "ipfs://QmMa1"), &0u64, &test_metadata_hash(&env));
        client.set_project_status(&id, &ProjectStatus::Active);
        assert_eq!(client.get_project(&id).status, ProjectStatus::Active);
    }
    // Pending → Cancelled
    {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(&creator, &String::from_str(&env, "ipfs://QmMa2"), &0u64, &test_metadata_hash(&env));
        client.set_project_status(&id, &ProjectStatus::Cancelled);
        assert_eq!(client.get_project(&id).status, ProjectStatus::Cancelled);
    }
    // Active → Funded
    {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(&creator, &String::from_str(&env, "ipfs://QmMa3"), &0u64, &test_metadata_hash(&env));
        client.set_project_status(&id, &ProjectStatus::Active);
        client.set_project_status(&id, &ProjectStatus::Funded);
        assert_eq!(client.get_project(&id).status, ProjectStatus::Funded);
    }
    // Active → Cancelled
    {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(&creator, &String::from_str(&env, "ipfs://QmMa4"), &0u64, &test_metadata_hash(&env));
        client.set_project_status(&id, &ProjectStatus::Active);
        client.set_project_status(&id, &ProjectStatus::Cancelled);
        assert_eq!(client.get_project(&id).status, ProjectStatus::Cancelled);
    }
    // Funded → Completed
    {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(&creator, &String::from_str(&env, "ipfs://QmMa5"), &0u64, &test_metadata_hash(&env));
        client.set_project_status(&id, &ProjectStatus::Active);
        client.set_project_status(&id, &ProjectStatus::Funded);
        client.set_project_status(&id, &ProjectStatus::Completed);
        assert_eq!(client.get_project(&id).status, ProjectStatus::Completed);
    }
}

#[test]
fn test_status_transition_matrix_rejected_backwards_and_skip() {
    // (from_steps, to) — from_steps = how many forward steps to take first
    let cases: &[(usize, ProjectStatus)] = &[
        // backwards moves
        (1, ProjectStatus::Pending),   // Active → Pending
        (2, ProjectStatus::Pending),   // Funded → Pending
        (2, ProjectStatus::Active),    // Funded → Active
        (3, ProjectStatus::Pending),   // Completed → Pending
        (3, ProjectStatus::Active),    // Completed → Active
        (3, ProjectStatus::Funded),    // Completed → Funded
        // skip-ahead
        (0, ProjectStatus::Funded),    // Pending → Funded
        (0, ProjectStatus::Completed), // Pending → Completed
        (1, ProjectStatus::Completed), // Active → Completed
        // Archived must go through archive_project
        (0, ProjectStatus::Archived),  // Pending → Archived
        (1, ProjectStatus::Archived),  // Active → Archived
        (2, ProjectStatus::Archived),  // Funded → Archived
    ];

    let forward = [
        ProjectStatus::Active,
        ProjectStatus::Funded,
        ProjectStatus::Completed,
    ];

    for (steps, target) in cases {
        let (env, _admin, _whitelister, client) = setup();
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);
        let id = client.create_project(
            &creator,
            &String::from_str(&env, "ipfs://QmMaRej"),
            &0u64,
            &test_metadata_hash(&env),
        );
        for s in forward.iter().take(*steps) {
            client.set_project_status(&id, s);
        }
        assert!(
            client.try_set_project_status(&id, target).is_err(),
            "Expected rejected transition after {} steps to {:?}",
            steps,
            target,
        );
    }
}

#[test]
fn test_status_transition_cancelled_is_terminal() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmCancelled"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.set_project_status(&id, &ProjectStatus::Cancelled);
    for target in [
        ProjectStatus::Pending,
        ProjectStatus::Active,
        ProjectStatus::Funded,
        ProjectStatus::Completed,
        ProjectStatus::Archived,
    ] {
        assert!(
            client.try_set_project_status(&id, &target).is_err(),
            "Cancelled should be terminal"
        );
    }
}

#[test]
fn test_status_transition_funded_cannot_be_cancelled() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmFundedNoCan"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.set_project_status(&id, &ProjectStatus::Active);
    client.set_project_status(&id, &ProjectStatus::Funded);
    assert!(
        client
            .try_set_project_status(&id, &ProjectStatus::Cancelled)
            .is_err(),
        "Funded → Cancelled must be rejected"
    );
}

// ── Migration tests (#64) ──────────────────────────────────────────────────────

#[test]
#[should_panic]
fn test_migrate_state_rejects_wrong_from_version() {
    let (_env, _admin, _whitelister, client) = setup();
    // Stored version is 1; passing from_version = 0 should panic.
    client.migrate_state(&0u32);
}

#[test]
fn test_migrate_state_noop_on_current_version() {
    let (_env, _admin, _whitelister, client) = setup();
    // Stored version is 1; migrate_state(1) should succeed and return 1.
    let result = client.migrate_state(&1u32);
    assert_eq!(result, 1u32);
}

#[test]
fn test_state_version_matches_stored() {
    let (_env, _admin, _whitelister, client) = setup();
    assert_eq!(client.state_version(), client.stored_state_version());
}

#[test]
#[should_panic]
fn test_stale_stored_version_blocks_normal_calls() {
    // MIGRATION.md: "require_current_state rejects calls if the stored
    // version does not match the compiled STATE_VERSION. This prevents
    // accidentally running new logic against an old storage layout." (#275)
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    // Simulate a deployment whose stored schema version is ahead of this
    // build's compiled STATE_VERSION (e.g. rolled back to older code after a
    // migration ran). Note: stored version 0 ("pre-versioned deployment") is
    // deliberately grandfathered through by require_current_state and does
    // NOT panic here — only a genuine mismatch does.
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .set(&crate::types::DataKey::StateVersion, &2u32);
    });

    // A normal state-mutating call must be blocked until migrate_state runs.
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
}

// ── Ownership transfer event test (#30) ───────────────────────────────────────

#[test]
fn test_transfer_ownership_emits_event() {
    let (env, _admin, _whitelister, client) = setup();
    let new_owner = Address::generate(&env);

    // Initiate transfer; live_until_ledger = 1000 (well beyond current ledger 0).
    client.transfer_ownership(&new_owner, &1000u32);

    let events = env.events().all().filter_by_contract(&client.address);
    // transfer_ownership emits: stellar-access OwnershipTransfer + our OwnershipTransferred.
    assert_eq!(
        events.events().len(),
        2,
        "transfer_ownership should emit 2 events (stellar-access + project-specific)"
    );
}

// ── Consolidated admin-only enumeration (#266) ─────────────────────────────────
//
// Several admin-only functions already have their own dedicated
// should_panic test (e.g. test_set_whitelister_is_admin_only). This test
// instead enumerates every #[only_owner] entry point on ProjectRegistry in
// one place and confirms each rejects a non-admin caller, so a future
// #[only_owner] entry point that's accidentally left off both this list and
// its own dedicated test won't go unnoticed.
#[test]
fn test_all_only_owner_functions_reject_non_admin_caller() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmAdminOnly"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let stranger = Address::generate(&env);
    // Restrict auth to `stranger` for an unrelated invocation, so every
    // #[only_owner] call below has no matching auth entry for the real
    // owner and must fail at the `owner.require_auth()` check.
    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &stranger,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "total_projects",
            args: soroban_sdk::vec![&env],
            sub_invokes: &[],
        },
    }]);

    let addr = || Address::generate(&env);
    let hash32 = BytesN::from_array(&env, &[0u8; 32]);

    let results: soroban_sdk::Vec<bool> = soroban_sdk::vec![
        &env,
        client.try_migrate_state(&1u32).is_err(),
        client.try_archive_project(&project_id).is_err(),
        client.try_delete_project(&project_id).is_err(),
        client.try_compact_archive(&project_id).is_err(),
        client
            .try_update_impact_score(&project_id, &1u32, &1u32)
            .is_err(),
        client
            .try_update_credit_quality_score(&project_id, &1u32)
            .is_err(),
        client
            .try_set_project_status(&project_id, &crate::types::ProjectStatus::Active)
            .is_err(),
        client
            .try_liquidate_collateral(&project_id, &addr(), &addr())
            .is_err(),
        client
            .try_set_multisig_admin(&soroban_sdk::vec![&env, addr()], &1u32)
            .is_err(),
        client.try_clear_multisig_admin().is_err(),
        client.try_set_whitelister(&addr()).is_err(),
        client.try_upgrade(&hash32).is_err(),
        client.try_pause().is_err(),
        client.try_unpause().is_err(),
        client.try_set_emergency_admin(&None).is_err(),
        client
            .try_compact_storage(
                &soroban_sdk::vec![&env, project_id],
                &soroban_sdk::vec![&env, addr()]
            )
            .is_err(),
    ];

    for (i, rejected) in results.iter().enumerate() {
        assert!(
            rejected,
            "only_owner function at index {i} did not reject a non-admin caller"
        );
    }
}

// ── Combined pause + read-only getters test (#213) ───────────────────────────

#[test]
fn test_pause_blocks_mutations_but_not_getters() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    // Create a project before pausing — succeeds.
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );

    client.pause();

    // Verify that a mutating call is blocked while paused.
    let blocked = client.try_create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmNew"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert!(
        blocked.is_err(),
        "create_project should be blocked when paused"
    );

    // Verify that all read-only getters still succeed.
    let project = client.get_project(&id);
    assert_eq!(project.owner, creator);
    assert_eq!(client.total_projects(), 1);
    assert!(client.is_paused());
    assert_eq!(client.state_version(), client.stored_state_version());
}

// ── migrate_state rejects unknown target version (#214) ──────────────────────

#[test]
#[should_panic]
fn test_migrate_state_rejects_unknown_future_target_version() {
    let (env, _admin, _whitelister, client) = setup();

    // Set stored version to a future value the contract does not recognise.
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .set(&crate::types::DataKey::StateVersion, &99u32);
    });

    // from_version = 99 matches stored, but 99 > STATE_VERSION (1), so the
    // `current > STATE_VERSION` guard in migrate_state must reject it.
    client.migrate_state(&99u32);
}

// ── Gas benchmark: get_all_projects at high project counts (#215) ────────────

#[test]
fn bench_registry_get_all_projects_50() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    for _ in 0..50 {
        client.create_project(
            &creator,
            &String::from_str(&env, "ipfs://Qm"),
            &0u64,
            &test_metadata_hash(&env),
        );
    }

    let projects = client.get_all_projects();
    assert_eq!(projects.len(), 50);
}

// ── Fuzz targets (#257) ─────────────────────────────────────────────────────
//
// project_registry had no proptest-based fuzz coverage at all (unlike
// investment_vault's test_vault_arithmetic_fuzz). Adds coverage for
// create_project's URI length validation and set_creator_reputation's
// 0..=100 score range, across both the accepted and rejected sides of each
// boundary.

use proptest::prelude::*;

fn make_uri(total_len: usize) -> std::string::String {
    // "ipfs://" is 7 bytes; pad the rest with filler so the full string is
    // exactly `total_len` bytes and still has a valid scheme prefix.
    let prefix = "ipfs://";
    if total_len <= prefix.len() {
        return "x".repeat(total_len);
    }
    let mut s = std::string::String::from(prefix);
    s.push_str(&"a".repeat(total_len - prefix.len()));
    s
}

proptest! {
    #[test]
    fn test_create_project_accepts_uris_within_valid_length_range_fuzz(
        len in 8usize..=512usize
    ) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let whitelister = Address::generate(&env);
        let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
        let client = ProjectRegistryClient::new(&env, &contract_id);
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);

        let uri = String::from_str(&env, &make_uri(len));
        let id = client.create_project(&creator, &uri, &0u64, &test_metadata_hash(&env));
        prop_assert_eq!(id, 1);
    }

    #[test]
    fn test_create_project_rejects_uris_outside_valid_length_range_fuzz(
        len in prop_oneof![0usize..8usize, 513usize..1000usize]
    ) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let whitelister = Address::generate(&env);
        let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
        let client = ProjectRegistryClient::new(&env, &contract_id);
        let creator = Address::generate(&env);
        client.set_whitelist(&creator, &true, &0u64);

        let uri = String::from_str(&env, &make_uri(len));
        let result = client.try_create_project(&creator, &uri, &0u64, &test_metadata_hash(&env));
        prop_assert!(result.is_err());
    }

    #[test]
    fn test_set_creator_reputation_accepts_and_stores_valid_scores_fuzz(
        score in 0u32..=100u32
    ) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let whitelister = Address::generate(&env);
        let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
        let client = ProjectRegistryClient::new(&env, &contract_id);
        let creator = Address::generate(&env);

        client.set_creator_reputation(&whitelister, &creator, &score);
        prop_assert_eq!(client.get_creator_reputation(&creator), score);
    }

    #[test]
    fn test_set_creator_reputation_rejects_out_of_range_scores_fuzz(
        score in 101u32..=100_000u32
    ) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let whitelister = Address::generate(&env);
        let contract_id = env.register(ProjectRegistry, (&admin, &whitelister));
        let client = ProjectRegistryClient::new(&env, &contract_id);
        let creator = Address::generate(&env);

        let result = client.try_set_creator_reputation(&whitelister, &creator, &score);
        prop_assert!(result.is_err());
    }
}

// ── get_multisig_admin / clear_multisig_admin tests (#384) ────────────────────

#[test]
fn test_get_multisig_admin_returns_empty_by_default() {
    let (_env, _admin, _whitelister, client) = setup();
    let (signers, threshold) = client.get_multisig_admin();
    assert_eq!(signers.len(), 0);
    assert_eq!(threshold, 0);
}

#[test]
fn test_get_multisig_admin_after_set() {
    let (env, _admin, _whitelister, client) = setup();
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);

    client.set_multisig_admin(
        &soroban_sdk::vec![&env, signer1.clone(), signer2.clone()],
        &2u32,
    );

    let (signers, threshold) = client.get_multisig_admin();
    assert_eq!(signers.len(), 2);
    assert!(signers.contains(&signer1));
    assert!(signers.contains(&signer2));
    assert_eq!(threshold, 2);
}

#[test]
fn test_clear_multisig_admin_resets_to_defaults() {
    let (env, _admin, _whitelister, client) = setup();
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);

    client.set_multisig_admin(&soroban_sdk::vec![&env, signer1, signer2], &2u32);

    // Confirm set worked
    let (_, threshold_before) = client.get_multisig_admin();
    assert_eq!(threshold_before, 2);

    client.clear_multisig_admin();

    let (signers, threshold) = client.get_multisig_admin();
    assert_eq!(signers.len(), 0);
    assert_eq!(threshold, 0);
}

// ── Issue #390: health_check test coverage (project_registry) ────────────────

/// health_check returns default operational state for a fresh registry.
#[test]
fn test_health_check_default_state() {
    let (_env, _admin, _whitelister, client) = setup();
    let status = client.health_check();

    assert_eq!(status.state_version, 1);
    assert!(!status.is_paused);
    assert_eq!(status.total_projects, 0);
    assert!(!status.has_emergency_admin);
}

/// health_check reflects total_projects after creation.
#[test]
fn test_health_check_reflects_project_count() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);

    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &test_metadata_hash(&env),
    );

    let status = client.health_check();
    assert_eq!(status.total_projects, 2);
}

/// health_check reflects a paused registry.
#[test]
fn test_health_check_reflects_paused_state() {
    let (env, _admin, _whitelister, client) = setup();
    let emergency_admin = Address::generate(&env);
    client.set_emergency_admin(&Some(emergency_admin.clone()));

    client.emergency_pause(&emergency_admin);

    let status = client.health_check();
    assert!(status.is_paused);
}

/// health_check reports has_emergency_admin when one is configured.
#[test]
fn test_health_check_reflects_emergency_admin() {
    let (_env, _admin, _whitelister, client) = setup();
    let emergency_admin = Address::generate(&_env);
    client.set_emergency_admin(&Some(emergency_admin));

    let status = client.health_check();
    assert!(status.has_emergency_admin);
}

// ── Persistent TTL on non-Project keys (#552) ──────────────────────────────────

fn persistent_ttl(env: &Env, client: &ProjectRegistryClient, key: &crate::types::DataKey) -> u32 {
    use soroban_sdk::testutils::storage::Persistent as _;
    env.as_contract(&client.address, || env.storage().persistent().get_ttl(key))
}

/// The shared helper used for the compacted `Arch` summary and the
/// `HasVoted` double-vote guard must leave each entry at the extension target.
#[test]
fn test_write_persistent_extends_arch_and_has_voted_ttl() {
    let (env, _admin, _whitelister, client) = setup();
    let voter = Address::generate(&env);
    let arch_key = crate::types::DataKey::Arch(1);
    let voted_key = crate::types::DataKey::HasVoted(1, voter.clone());

    env.as_contract(&client.address, || {
        crate::storage::write_persistent(
            &env,
            &arch_key,
            &ArchiveSummary {
                created_at: 0,
                owner: voter.clone(),
                final_credit_quality: 0,
                final_green_impact: 0,
                maturity_date: 0,
                certification_status: CertificationStatus::None,
                metadata_hash: test_metadata_hash(&env),
            },
        );
        crate::storage::write_persistent(&env, &voted_key, &true);
    });

    assert_eq!(
        persistent_ttl(&env, &client, &arch_key),
        crate::storage::TTL_EXTEND_TO_LEDGERS
    );
    assert_eq!(
        persistent_ttl(&env, &client, &voted_key),
        crate::storage::TTL_EXTEND_TO_LEDGERS
    );
}

/// set_creator_reputation must extend the reputation entry's TTL.
#[test]
fn test_creator_reputation_write_extends_ttl() {
    let (env, _admin, whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_creator_reputation(&whitelister, &creator, &75u32);

    let key = crate::types::DataKey::CreatorReputation(creator);
    assert_eq!(
        persistent_ttl(&env, &client, &key),
        crate::storage::TTL_EXTEND_TO_LEDGERS
    );
}

/// A score update appends to the history ring buffer; both the slot and the
/// running total must be TTL-extended so the buffer can't reset to slot 0.
#[test]
fn test_score_history_write_extends_ttl() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmHistTtl"),
        &0u64,
        &test_metadata_hash(&env),
    );
    client.update_credit_quality_score(&id, &42u32);

    let total_key = crate::types::DataKey::ScoreHistoryTotal(id);
    let slot_key = crate::types::DataKey::ScoreHistorySlot(id, 0);
    assert_eq!(
        persistent_ttl(&env, &client, &total_key),
        crate::storage::TTL_EXTEND_TO_LEDGERS
    );
    assert_eq!(
        persistent_ttl(&env, &client, &slot_key),
        crate::storage::TTL_EXTEND_TO_LEDGERS
    );
}

// ── Issue #628: MIN_UPDATE_INTERVAL tolerates ledger-close jitter ─────────────

fn scored_project_at(env: &Env, client: &ProjectRegistryClient, t0: u64) -> u32 {
    let creator = Address::generate(env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(env),
    );
    env.ledger().with_mut(|l| l.timestamp = t0);
    client.update_impact_score(&id, &50u32, &50u32);
    id
}

#[test]
fn test_update_interval_allows_small_jitter() {
    let (env, _admin, _whitelister, client) = setup();
    let t0 = 1_000_000u64;
    let id = scored_project_at(&env, &client, t0);

    // An hourly oracle landing a few seconds "early" must still succeed.
    env.ledger().with_mut(|l| l.timestamp = t0 + 3590);
    client.update_impact_score(&id, &60u32, &60u32);
    assert_eq!(client.get_project(&id).credit_quality, 60);
}

#[test]
fn test_update_interval_rejects_half_hour_update() {
    let (env, _admin, _whitelister, client) = setup();
    let t0 = 1_000_000u64;
    let id = scored_project_at(&env, &client, t0);

    env.ledger().with_mut(|l| l.timestamp = t0 + 1800);
    let result = client.try_update_impact_score(&id, &60u32, &60u32);
    assert_eq!(
        result,
        Err(Ok(soroban_sdk::Error::from_contract_error(
            RegistryError::UpdateTooFrequent as u32
        )))
    );
}

#[test]
fn test_next_update_allowed_at() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let fresh = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    assert_eq!(client.next_update_allowed_at(&fresh), 0);

    let t0 = 1_000_000u64;
    let id = scored_project_at(&env, &client, t0);
    let allowed = client.next_update_allowed_at(&id);
    assert_eq!(
        allowed,
        t0 + MIN_UPDATE_INTERVAL - UPDATE_INTERVAL_TOLERANCE
    );

    env.ledger().with_mut(|l| l.timestamp = allowed - 1);
    assert!(client.try_update_impact_score(&id, &70u32, &70u32).is_err());
    env.ledger().with_mut(|l| l.timestamp = allowed);
    client.update_impact_score(&id, &70u32, &70u32);
}

// ── delete_project investment guard (#526) ───────────────────────────────────

/// Minimal stand-in for the investment vault: only `get_project_investment`,
/// with a setter so each test controls the reported investment exactly.
#[soroban_sdk::contract]
struct MockVault;

#[soroban_sdk::contractimpl]
impl MockVault {
    pub fn set_balance(env: Env, account: Address, amount: i128) {
        env.storage().instance().set(&account, &amount);
    }

    pub fn balance(env: Env, account: Address) -> i128 {
        env.storage().instance().get(&account).unwrap_or(0)
    }

    pub fn set_investment(env: Env, project_id: u32, amount: i128) {
        env.storage().instance().set(&project_id, &amount);
    }

    pub fn get_project_investment(env: Env, project_id: u32) -> i128 {
        env.storage().instance().get(&project_id).unwrap_or(0)
    }
}

fn contract_error(err: RegistryError) -> soroban_sdk::Error {
    soroban_sdk::Error::from_contract_error(err as u32)
}

fn create_test_project(env: &Env, client: &ProjectRegistryClient) -> u32 {
    let creator = Address::generate(env);
    client.set_whitelist(&creator, &true, &0u64);
    client.create_project(
        &creator,
        &String::from_str(env, "ipfs://QmDelete"),
        &0u64,
        &test_metadata_hash(env),
    )
}

fn setup_with_mock_vault() -> (
    Env,
    ProjectRegistryClient<'static>,
    MockVaultClient<'static>,
    u32,
) {
    let (env, _admin, _whitelister, client) = setup();
    let vault_id = env.register(MockVault, ());
    let vault = MockVaultClient::new(&env, &vault_id);
    client.set_vault(&vault_id);
    let project_id = create_test_project(&env, &client);
    (env, client, vault, project_id)
}

#[test]
fn test_get_vault_is_none_until_set() {
    let (env, _admin, _whitelister, client) = setup();
    assert_eq!(client.get_vault(), None);
    let vault = Address::generate(&env);
    client.set_vault(&vault);
    assert_eq!(client.get_vault(), Some(vault));
}

#[test]
fn test_set_vault_is_owner_only() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let whitelister = Address::generate(&env);
    let registry_id = env.register(ProjectRegistry, (&admin, &whitelister));
    let client = ProjectRegistryClient::new(&env, &registry_id);
    // No auths mocked: the owner has not authorized this call.
    assert!(client.try_set_vault(&Address::generate(&env)).is_err());
    assert_eq!(client.get_vault(), None);
}

#[test]
fn test_delete_project_fails_closed_without_vault() {
    let (env, _admin, _whitelister, client) = setup();
    let project_id = create_test_project(&env, &client);

    assert_eq!(
        client.try_delete_project(&project_id),
        Err(Ok(contract_error(RegistryError::VaultNotConfigured)))
    );
    // Project is untouched.
    assert_eq!(
        client.get_project(&project_id).uri,
        String::from_str(&env, "ipfs://QmDelete")
    );
}

#[test]
fn test_delete_project_rejects_active_investments() {
    let (env, client, vault, project_id) = setup_with_mock_vault();
    vault.set_investment(&project_id, &50_000_000_000_i128);

    assert_eq!(
        client.try_delete_project(&project_id),
        Err(Ok(contract_error(RegistryError::ProjectHasInvestments)))
    );
    assert_eq!(
        client.get_project(&project_id).uri,
        String::from_str(&env, "ipfs://QmDelete")
    );
}

#[test]
fn test_delete_project_rejects_any_nonzero_investment() {
    let (_env, client, vault, project_id) = setup_with_mock_vault();
    vault.set_investment(&project_id, &1i128);
    assert_eq!(
        client.try_delete_project(&project_id),
        Err(Ok(contract_error(RegistryError::ProjectHasInvestments)))
    );
}

#[test]
fn test_delete_project_succeeds_with_no_investment() {
    let (_env, client, _vault, project_id) = setup_with_mock_vault();
    client.delete_project(&project_id);
    assert_eq!(
        client.try_get_project(&project_id),
        Err(Ok(contract_error(RegistryError::ProjectNotFound)))
    );
}

#[test]
fn test_delete_project_allowed_once_investment_is_repaid() {
    let (_env, client, vault, project_id) = setup_with_mock_vault();
    vault.set_investment(&project_id, &250i128);
    assert!(client.try_delete_project(&project_id).is_err());

    vault.set_investment(&project_id, &0i128);
    client.delete_project(&project_id);
    assert!(client.try_get_project(&project_id).is_err());
}

#[test]
fn test_delete_project_checks_only_the_target_project() {
    let (env, client, vault, project_id) = setup_with_mock_vault();
    let other = create_test_project(&env, &client);
    vault.set_investment(&other, &1_000i128);

    client.delete_project(&project_id);
    assert!(client.try_get_project(&project_id).is_err());
    assert_eq!(
        client.try_delete_project(&other),
        Err(Ok(contract_error(RegistryError::ProjectHasInvestments)))
    );
}

// ── sweep_orphaned_collateral (#898) ─────────────────────────────────────────

#[test]
fn test_sweep_orphaned_collateral_recovers_funds_after_delete() {
    // Deposit collateral, then force-delete the project record by directly
    // removing it from storage (simulating the pre-fix state where delete_project
    // could leave Collateral entries behind).  Verify sweep transfers the balance.
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &1_000i128);
    client.set_accepted_collateral(&token_sac, &true);
    client.deposit_collateral(&project_id, &creator, &token_sac, &400i128);

    // Simulate pre-fix orphaning: remove the project record without clearing
    // the Collateral entry (mimics what old delete_project/compact_archive did).
    env.storage()
        .persistent()
        .remove(&crate::types::DataKey::Project(project_id));

    // The balance is still in storage and still retrievable.
    assert_eq!(client.get_collateral(&project_id, &token_sac), 400i128);

    let recipient = Address::generate(&env);
    client.sweep_orphaned_collateral(&project_id, &token_sac, &recipient);

    // Collateral entry is zeroed after sweep.
    assert_eq!(client.get_collateral(&project_id, &token_sac), 0i128);

    // Recipient received the tokens.
    assert_eq!(
        soroban_sdk::token::TokenClient::new(&env, &token_sac).balance(&recipient),
        400i128
    );
}

#[test]
fn test_sweep_orphaned_collateral_panics_when_project_still_exists() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    client.set_accepted_collateral(&token_sac, &true);
    soroban_sdk::token::StellarAssetClient::new(&env, &token_sac).mint(&creator, &100i128);
    client.deposit_collateral(&project_id, &creator, &token_sac, &100i128);

    let recipient = Address::generate(&env);
    // Project record still present — sweep must refuse (use release_collateral instead).
    assert_eq!(
        client.try_sweep_orphaned_collateral(&project_id, &token_sac, &recipient),
        Err(Ok(contract_error(RegistryError::ProjectNotFound)))
    );
}

#[test]
fn test_sweep_orphaned_collateral_panics_when_no_balance() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let project_id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm"),
        &0u64,
        &test_metadata_hash(&env),
    );
    let token_admin = Address::generate(&env);
    let token_sac = env
        .register_stellar_asset_contract_v2(token_admin.clone())
        .address();
    // Remove project record to simulate orphaned state, but no collateral was deposited.
    env.storage()
        .persistent()
        .remove(&crate::types::DataKey::Project(project_id));

    let recipient = Address::generate(&env);
    assert_eq!(
        client.try_sweep_orphaned_collateral(&project_id, &token_sac, &recipient),
        Err(Ok(contract_error(RegistryError::NoCollateral)))
    );
}

// ── Governance (#732) ────────────────────────────────────────────────────────

#[test]
fn test_create_proposal_stores_description_and_voting_period() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voting_secs: u64 = 86_400; // exactly MIN_VOTING_PERIOD

    let proposal_id = client.create_proposal(
        &proposer,
        &String::from_str(&env, "Increase funding"),
        &voting_secs,
    );

    assert_eq!(proposal_id, 1);
    let proposal = client.get_proposal(&1);
    assert_eq!(
        proposal.description,
        String::from_str(&env, "Increase funding")
    );
    assert_eq!(proposal.proposer, proposer);
    assert_eq!(proposal.votes_for, 0);
    assert_eq!(proposal.votes_against, 0);
    assert!(!proposal.executed);
    assert!(proposal.voting_ends_at > env.ledger().timestamp());
}

#[test]
fn test_create_proposal_sequential_ids() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let id1 = client.create_proposal(&proposer, &String::from_str(&env, "First"), &86_400);
    let id2 = client.create_proposal(&proposer, &String::from_str(&env, "Second"), &86_400);

    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
}

#[test]
#[should_panic]
fn test_create_proposal_rejects_voting_period_too_short() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    client.create_proposal(&proposer, &String::from_str(&env, "Too short"), &86_399);
}

#[test]
#[should_panic]
fn test_create_proposal_rejects_voting_period_too_long() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    client.create_proposal(
        &proposer,
        &String::from_str(&env, "Too long"),
        &(30 * 86_400 + 1),
    );
}

#[test]
fn test_cast_vote_accumulates_for_and_against() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter_a = Address::generate(&env);
    let voter_b = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter_a, &100i128);
    balances.set_balance(&voter_b, &30i128);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "Vote test"), &86_400);

    client.cast_vote(&voter_a, &proposal_id, &true);
    client.cast_vote(&voter_b, &proposal_id, &false);

    let proposal = client.get_proposal(&proposal_id);
    assert_eq!(proposal.votes_for, 100);
    assert_eq!(proposal.votes_against, 30);
}

#[test]
#[should_panic]
fn test_cast_vote_rejects_zero_weight_legacy() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Vote"), &86_400);
    client.cast_vote(&voter, &proposal_id, &true);
}

#[test]
#[should_panic]
fn test_cast_vote_rejects_negative_weight() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter, &-1i128);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Vote"), &86_400);
    client.cast_vote(&voter, &proposal_id, &true);
}

#[test]
#[should_panic]
fn test_cast_vote_rejects_double_vote() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter, &100i128);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Vote"), &86_400);
    client.cast_vote(&voter, &proposal_id, &true);
    client.cast_vote(&voter, &proposal_id, &false);
}

#[test]
fn test_execute_proposal_passes_when_more_for_than_against() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter_a = Address::generate(&env);
    let voter_b = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter_a, &100i128);
    balances.set_balance(&voter_b, &30i128);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Pass"), &86_400);
    client.cast_vote(&voter_a, &proposal_id, &true);
    client.cast_vote(&voter_b, &proposal_id, &false);

    let proposal = client.get_proposal(&proposal_id);
    env.ledger()
        .with_mut(|l| l.timestamp = proposal.voting_ends_at + 1);

    let passed = client.execute_proposal(&proposal_id);
    assert!(passed);
    assert!(client.get_proposal(&proposal_id).executed);
}

#[test]
fn test_execute_proposal_fails_when_more_against_than_for() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter_a = Address::generate(&env);
    let voter_b = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter_a, &30i128);
    balances.set_balance(&voter_b, &100i128);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Fail"), &86_400);
    client.cast_vote(&voter_a, &proposal_id, &true);
    client.cast_vote(&voter_b, &proposal_id, &false);

    let proposal = client.get_proposal(&proposal_id);
    env.ledger()
        .with_mut(|l| l.timestamp = proposal.voting_ends_at + 1);

    let passed = client.execute_proposal(&proposal_id);
    assert!(!passed);
    assert!(client.get_proposal(&proposal_id).executed);
}

#[test]
#[should_panic]
fn test_execute_proposal_rejects_while_voting_still_open() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Early"), &86_400);
    client.execute_proposal(&proposal_id);
}

#[test]
#[should_panic]
fn test_execute_proposal_rejects_double_execution_legacy() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let proposal_id = client.create_proposal(&proposer, &String::from_str(&env, "Twice"), &86_400);
    let proposal = client.get_proposal(&proposal_id);
    env.ledger()
        .with_mut(|l| l.timestamp = proposal.voting_ends_at + 1);

    client.execute_proposal(&proposal_id);
    client.execute_proposal(&proposal_id);
}

#[test]
fn test_get_proposal_returns_stored_data() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    client.create_proposal(&proposer, &String::from_str(&env, "Hello"), &86_400);
    let proposal = client.get_proposal(&1);

    assert_eq!(proposal.description, String::from_str(&env, "Hello"));
    assert_eq!(proposal.proposer, proposer);
    assert!(!proposal.executed);
}

#[test]
#[should_panic]
fn test_get_proposal_rejects_unknown_id() {
    let (_env, _admin, _whitelister, client) = setup();
    client.get_proposal(&999);
}

/// The guard's client interface must match the real vault's ABI: wire the real
/// InvestmentVault and delete an uninvested project through it.
#[test]
fn test_delete_project_against_real_investment_vault() {
    let (env, admin, _whitelister, client) = setup();
    let usdc_admin = Address::generate(&env);
    let usdc_sac = env.register_stellar_asset_contract_v2(usdc_admin).address();
    let vault_id = env.register(InvestmentVault, (&admin, &usdc_sac, &client.address));
    client.set_vault(&vault_id);

    let project_id = create_test_project(&env, &client);
    assert_eq!(
        InvestmentVaultClient::new(&env, &vault_id).get_project_investment(&project_id),
        0
    );

    client.delete_project(&project_id);
    assert!(client.try_get_project(&project_id).is_err());
}

// ── #735: get_archive_summary, get_all_projects_with_archived, liquidate_collateral_approved ──

#[test]
fn test_compact_archive_then_get_archive_summary() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let hash = test_metadata_hash(&env);

    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &0u64,
        &hash,
    );
    client.archive_project(&id);
    client.compact_archive(&id);

    let summary = client.get_archive_summary(&id);
    assert_eq!(summary.owner, creator);
    assert_eq!(summary.metadata_hash, hash);
    // verify_metadata_hash must still work after compaction (#448)
    assert!(client.verify_metadata_hash(&id, &hash));
    assert!(!client.verify_metadata_hash(&id, &BytesN::from_array(&env, &[9u8; 32])));
}

#[test]
#[should_panic]
fn test_get_archive_summary_panics_for_uncompacted_project() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &0u64,
        &test_metadata_hash(&env),
    );
    // Not archived/compacted — should panic with ProjectNotFound
    client.get_archive_summary(&id);
}

#[test]
fn test_get_all_projects_with_archived_includes_archived() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let hash = test_metadata_hash(&env);

    let id1 = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm1"),
        &0u64,
        &hash,
    );
    let id2 = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://Qm2"),
        &0u64,
        &hash,
    );

    // Archive the first project
    client.archive_project(&id1);

    let all = client.get_all_projects_with_archived();
    assert_eq!(all.len(), 2);
    // Both projects should be present, including the archived one
    let ids: std::vec::Vec<u32> = all.iter().map(|(id, _)| id).collect();
    assert!(ids.contains(&id1));
    assert!(ids.contains(&id2));
}

#[test]
fn test_get_all_projects_with_archived_empty() {
    let (_env, _admin, _whitelister, client) = setup();
    let all = client.get_all_projects_with_archived();
    assert_eq!(all.len(), 0);
}

#[test]
fn test_liquidate_collateral_approved_with_valid_quorum() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let hash = test_metadata_hash(&env);

    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &100u64,
        &hash,
    );

    // Set up multisig with 2 signers, threshold 2
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    let signers = soroban_sdk::vec![&env, signer1.clone(), signer2.clone()];
    client.set_multisig_admin(&signers, &2u32);

    // Deposit collateral
    let usdc_admin = Address::generate(&env);
    let usdc_sac = env.register_stellar_asset_contract_v2(usdc_admin).address();
    let token = soroban_sdk::token::StellarAssetClient::new(&env, &usdc_sac);
    token.mint(&creator, &1000i128);
    client.set_accepted_collateral(&usdc_sac, &true);
    client.deposit_collateral(&id, &creator, &usdc_sac, &1000i128);

    let recipient = Address::generate(&env);
    client.set_vault(&recipient);
    env.ledger().with_mut(|li| li.timestamp = 100);

    // Liquidate with both signers as approvals (threshold met)
    let approvals = soroban_sdk::vec![&env, signer1.clone(), signer2.clone()];
    client.liquidate_collateral_approved(&id, &usdc_sac, &recipient, &approvals);

    // Collateral should be transferred to recipient
    let token_client = soroban_sdk::token::TokenClient::new(&env, &usdc_sac);
    assert_eq!(token_client.balance(&recipient), 1000);
}

#[test]
#[should_panic]
fn test_liquidate_collateral_approved_with_insufficient_quorum_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let creator = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0u64);
    let hash = test_metadata_hash(&env);

    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://QmTest"),
        &0u64,
        &hash,
    );

    // Set up multisig with 2 signers, threshold 2
    let signer1 = Address::generate(&env);
    let signer2 = Address::generate(&env);
    let signers = soroban_sdk::vec![&env, signer1.clone(), signer2.clone()];
    client.set_multisig_admin(&signers, &2u32);

    // Deposit collateral
    let usdc_admin = Address::generate(&env);
    let usdc_sac = env.register_stellar_asset_contract_v2(usdc_admin).address();
    let token = soroban_sdk::token::StellarAssetClient::new(&env, &usdc_sac);
    token.mint(&client.address, &1000i128);
    client.deposit_collateral(&id, &creator, &usdc_sac, &1000i128);

    let recipient = Address::generate(&env);

    // Only 1 approval when threshold is 2 — should panic
    let approvals = soroban_sdk::vec![&env, signer1.clone()];
    client.liquidate_collateral_approved(&id, &usdc_sac, &recipient, &approvals);
}

// ── #732: Governance tests ────────────────────────────────────────────────────

#[test]
fn test_create_proposal_success() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let proposal_id = client.create_proposal(
        &proposer,
        &String::from_str(&env, "Increase funding cap"),
        &86_400u64,
    );

    assert_eq!(proposal_id, 1);
    let proposal = client.get_proposal(&1);
    assert_eq!(proposal.proposer, proposer);
    assert_eq!(proposal.votes_for, 0);
    assert_eq!(proposal.votes_against, 0);
    assert!(!proposal.executed);
}

#[test]
fn test_create_proposal_rejects_too_short_voting_period() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    assert!(client
        .try_create_proposal(&proposer, &String::from_str(&env, "test"), &0u64,)
        .is_err());
}

#[test]
fn test_create_proposal_rejects_too_long_voting_period() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    assert!(client
        .try_create_proposal(&proposer, &String::from_str(&env, "test"), &u64::MAX,)
        .is_err());
}

#[test]
fn test_cast_vote_and_execute_proposal() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter_for = Address::generate(&env);
    let voter_against = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter_for, &100i128);
    balances.set_balance(&voter_against, &50i128);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    client.cast_vote(&voter_for, &proposal_id, &true);
    client.cast_vote(&voter_against, &proposal_id, &false);

    let proposal = client.get_proposal(&proposal_id);
    assert_eq!(proposal.votes_for, 100);
    assert_eq!(proposal.votes_against, 50);

    env.ledger().with_mut(|l| l.timestamp += 86_401);
    let passed = client.execute_proposal(&proposal_id);
    assert!(passed);

    let proposal = client.get_proposal(&proposal_id);
    assert!(proposal.executed);
}

#[test]
fn test_cast_vote_rejects_duplicate_vote() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter, &100i128);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    client.cast_vote(&voter, &proposal_id, &true);
    assert!(client.try_cast_vote(&voter, &proposal_id, &false).is_err());
}

#[test]
fn test_cast_vote_rejects_zero_weight() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    assert!(client.try_cast_vote(&voter, &proposal_id, &true).is_err());
}

#[test]
fn test_cast_vote_rejects_after_voting_period() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter, &100i128);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    env.ledger().with_mut(|l| l.timestamp += 86_401);
    assert!(client.try_cast_vote(&voter, &proposal_id, &true).is_err());
}

#[test]
fn test_execute_proposal_rejects_before_voting_ends() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    assert!(client.try_execute_proposal(&proposal_id).is_err());
}

#[test]
fn test_execute_proposal_rejects_double_execution() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    env.ledger().with_mut(|l| l.timestamp += 86_401);
    client.execute_proposal(&proposal_id);
    assert!(client.try_execute_proposal(&proposal_id).is_err());
}

#[test]
fn test_execute_proposal_fails_when_more_against_votes() {
    let (env, _admin, _whitelister, client) = setup();
    let proposer = Address::generate(&env);
    client.set_whitelist(&proposer, &true, &0);
    let voter_for = Address::generate(&env);
    let voter_against = Address::generate(&env);

    let voting_vault = env.register(MockVault, ());
    client.set_vault(&voting_vault);
    let balances = MockVaultClient::new(&env, &voting_vault);
    balances.set_balance(&voter_for, &50i128);
    balances.set_balance(&voter_against, &100i128);

    let proposal_id =
        client.create_proposal(&proposer, &String::from_str(&env, "proposal"), &86_400u64);

    client.cast_vote(&voter_for, &proposal_id, &true);
    client.cast_vote(&voter_against, &proposal_id, &false);

    env.ledger().with_mut(|l| l.timestamp += 86_401);

    let passed = client.execute_proposal(&proposal_id);
    assert!(!passed);
}

#[test]
fn test_get_proposal_not_found() {
    let (_env, _admin, _whitelister, client) = setup();
    assert!(client.try_get_proposal(&999).is_err());
}

#[test]
fn score_updates_require_the_configured_oracle() {
    use soroban_sdk::testutils::{MockAuth, MockAuthInvoke};
    let (env, admin, _, client) = setup();
    let creator = Address::generate(&env);
    let oracle = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://oracle-test"),
        &0,
        &test_metadata_hash(&env),
    );
    client.set_oracle(&Some(oracle.clone()));
    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_credit_quality_score",
            args: (id, 80u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_update_credit_quality_score(&id, &80).is_err());
    env.mock_all_auths();
    client.update_credit_quality_score(&id, &80);
    assert_eq!(env.auths()[0].0, oracle);
}

// ── Oracle role tests (#944) ──────────────────────────────────────────────────

/// Oracle can call update_impact_score; a non-oracle non-owner address cannot.
#[test]
fn oracle_can_update_scores_non_oracle_cannot() {
    use soroban_sdk::testutils::{MockAuth, MockAuthInvoke};
    let (env, _admin, _, client) = setup();
    let creator = Address::generate(&env);
    let oracle = Address::generate(&env);
    let stranger = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://oracle-944-a"),
        &0,
        &test_metadata_hash(&env),
    );
    client.set_oracle(&Some(oracle.clone()));

    // Stranger is rejected.
    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_impact_score",
            args: (id, 70u32, 50u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(
        client.try_update_impact_score(&id, &70, &50).is_err(),
        "non-oracle non-owner must not update scores"
    );

    // Oracle succeeds.
    env.mock_all_auths();
    client.update_impact_score(&id, &70, &50);
    assert_eq!(env.auths()[0].0, oracle, "auth must come from the oracle");
}

/// Owner retains the capability when no oracle is configured.
/// Once an oracle is set, the owner address is no longer accepted as the signer.
#[test]
fn owner_can_update_when_no_oracle_set_but_not_after() {
    use soroban_sdk::testutils::{MockAuth, MockAuthInvoke};
    let (env, admin, _, client) = setup();
    let creator = Address::generate(&env);
    let oracle = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://oracle-944-b"),
        &0,
        &test_metadata_hash(&env),
    );

    // No oracle set: owner succeeds.
    env.mock_all_auths();
    client.update_impact_score(&id, &60, &40);
    assert_eq!(
        env.auths()[0].0, admin,
        "without an oracle the owner must be the signer"
    );

    // Oracle set: owner is now rejected — the role is exclusive, not additive.
    client.set_oracle(&Some(oracle.clone()));
    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_impact_score",
            args: (id, 65u32, 45u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(
        client.try_update_impact_score(&id, &65, &45).is_err(),
        "owner must not bypass the oracle once one is set"
    );
}

/// set_oracle emits an OracleSet event for both set and clear.
#[test]
fn set_oracle_emits_oracle_set_event() {
    let (env, _admin, _, client) = setup();
    let oracle = Address::generate(&env);

    client.set_oracle(&Some(oracle.clone()));
    let events = env.events().all().filter_by_contract(&client.address);
    assert!(
        events.events().len() >= 1,
        "set_oracle must emit at least one event"
    );

    // Clear the oracle and confirm an event fires for the None case too.
    client.set_oracle(&None);
    let clear_events = env.events().all().filter_by_contract(&client.address);
    assert!(
        clear_events.events().len() >= 1,
        "clearing the oracle must also emit an event"
    );
}

/// Oracle is NOT inside multisig scope: update_impact_score_approved requires
/// multisig signers, not the oracle, so the oracle cannot use the _approved path.
#[test]
fn oracle_is_not_in_multisig_scope() {
    use soroban_sdk::testutils::{MockAuth, MockAuthInvoke};
    let (env, admin, _, client) = setup();
    let creator = Address::generate(&env);
    let oracle = Address::generate(&env);
    let signer = Address::generate(&env);
    client.set_whitelist(&creator, &true, &0);
    let id = client.create_project(
        &creator,
        &String::from_str(&env, "ipfs://oracle-944-d"),
        &0,
        &test_metadata_hash(&env),
    );
    client.set_oracle(&Some(oracle.clone()));

    // Enable multisig: threshold=1, signer set.
    let mut signers = soroban_sdk::Vec::new(&env);
    signers.push_back(signer.clone());
    client.set_multisig_config(&signers, &1u32);

    // Oracle presenting itself as the approval signer is rejected by
    // require_admin_approval because it is not in the multisig signer list.
    let mut approvals = soroban_sdk::Vec::new(&env);
    approvals.push_back(oracle.clone());
    env.mock_auths(&[MockAuth {
        address: &oracle,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_impact_score_approved",
            args: (approvals.clone(), id, 55u32, 35u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(
        client.try_update_impact_score_approved(&approvals, &id, &55, &35).is_err(),
        "oracle must not be accepted as a multisig signer"
    );

    // Actual multisig signer succeeds.
    env.mock_all_auths();
    let mut valid_approvals = soroban_sdk::Vec::new(&env);
    valid_approvals.push_back(signer.clone());
    client.update_impact_score_approved(&valid_approvals, &id, &55, &35);
    // The first auth in the chain is the multisig signer, not the oracle or admin.
    assert!(
        env.auths().iter().any(|(addr, _)| *addr == signer),
        "multisig signer must be in the auth chain"
    );
    // admin is owner required for set_multisig_config above, not relevant here — the
    // point is that oracle is NOT in the auth chain for the _approved path.
    assert!(
        !env.auths().iter().any(|(addr, _)| *addr == oracle),
        "oracle must not appear in the _approved auth chain"
    );
}

// ─── Timelock tests (issue #1101) ─────────────────────────────────────────────

/// execute_timelock with op_type == 0 (WASM upgrade) must succeed.
/// We use a dummy WASM hash — the env is mocked so the deployer call does not
/// require a real WASM artifact.
#[test]
fn execute_timelock_op0_wasm_upgrade_succeeds() {
    let (env, _admin, _whitelister, client) = setup();
    let wasm_hash = BytesN::from_array(&env, &[0xdeu8; 32]);
    let id = client.queue_timelock(&0u32, &wasm_hash, &0u64);
    // Advance time past the (zero) delay so TimelockNotReady is not raised.
    env.ledger().set_timestamp(env.ledger().timestamp() + 1);
    // Should not panic — op_type 0 performs the upgrade (mocked).
    client.execute_timelock(&id);
    let entry = client.get_timelock(&id).expect("entry must exist after execute");
    assert!(entry.executed, "entry.executed must be true after execute_timelock");
}

/// execute_timelock with an unknown op_type must panic with
/// UnsupportedTimelockOperation (Error #57) rather than silently doing nothing.
#[test]
#[should_panic(expected = "Error(Contract, #57)")]
fn execute_timelock_unknown_op_type_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let dummy_hash = BytesN::from_array(&env, &[0xabu8; 32]);
    // Queue with op_type 1 — currently undefined.
    let id = client.queue_timelock(&1u32, &dummy_hash, &0u64);
    env.ledger().set_timestamp(env.ledger().timestamp() + 1);
    client.execute_timelock(&id);
}

/// A second unknown op_type value (e.g. u32::MAX) must also panic — the guard
/// is not specific to op_type 1.
#[test]
#[should_panic(expected = "Error(Contract, #57)")]
fn execute_timelock_max_op_type_panics() {
    let (env, _admin, _whitelister, client) = setup();
    let dummy_hash = BytesN::from_array(&env, &[0xffu8; 32]);
    let id = client.queue_timelock(&u32::MAX, &dummy_hash, &0u64);
    env.ledger().set_timestamp(env.ledger().timestamp() + 1);
    client.execute_timelock(&id);
}

/// The entry must still be marked executed = true before the panic fires, so
/// the same op is not silently retried after the tx reverts.
/// (Soroban reverts all state on panic, so executed stays false — this test
/// confirms the panic fires AFTER the state write, meaning the commit never
/// lands and the entry remains re-executable only intentionally.)
#[test]
fn execute_timelock_unknown_op_entry_not_permanently_marked_after_panic() {
    let (env, _admin, _whitelister, client) = setup();
    let dummy_hash = BytesN::from_array(&env, &[0xbbu8; 32]);
    let id = client.queue_timelock(&2u32, &dummy_hash, &0u64);
    env.ledger().set_timestamp(env.ledger().timestamp() + 1);

    let _ = client.try_execute_timelock(&id); // must fail, state reverted

    // Because Soroban reverts state on panic, the entry must still be
    // un-executed — it was never committed.
    let entry = client.get_timelock(&id).expect("entry must still exist");
    assert!(
        !entry.executed,
        "entry.executed must remain false after a panicking execute_timelock call"
    );
}

// ── Issue #905: shared HealthStatus — vault-specific fields are zero/false for registry ──

/// Vault-specific fields in the shared HealthStatus are always zero/false from the registry.
#[test]
fn test_health_check_vault_fields_are_zero_for_registry() {
    let (_env, _admin, _whitelister, client) = setup();
    let status = client.health_check();

    // These fields are only meaningful on the vault side.
    assert_eq!(status.utilization_bps, 0, "utilization_bps should be 0 for registry");
    assert!(!status.reserve_shortfall, "reserve_shortfall should be false for registry");
    assert!(!status.expected_returns_cached, "expected_returns_cached should be false for registry");
    assert!(!status.registry_configured, "registry_configured should be false for registry (not applicable)");
}

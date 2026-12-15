use std::collections::HashMap;
use std::str::FromStr;

use near_plugins::{AccessControllable, Pausable};
use near_sdk::json_types::U128;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{
    borsh, test_vm_config, testing_env, AccountId, NearToken, PromiseOrValue, PromiseResult,
    RuntimeFeesConfig,
};
use omni_types::locker_args::FinTransferArgs;
use omni_types::prover_result::{InitTransferMessage, ProverResult};
use omni_types::sol_address::SolAddress;
use omni_types::{ChainKind, EvmAddress, Fee, Nonce, OmniAddress, TransferId};

use crate::fast_prover::FastProverConfig;
use crate::storage::Decimals;
use crate::{Contract, Role};

const DAO: &str = "dao.testnet";
const RELAYER: &str = "relayer.testnet";
const FACTORY: &str = "0x1234567890123456789012345678901234567890";
const TOKEN: &str = "ft_contract.testnet";
/// The USD value equals the amount.
const PRICE_ONE_TO_ONE: u128 = 1_000_000_000_000_000_000_000_000;

fn account(name: &str) -> AccountId {
    name.parse().unwrap()
}

fn set_env(predecessor: &str, deposit: NearToken, promise_results: Vec<PromiseResult>) {
    testing_env!(
        VMContextBuilder::new()
            .predecessor_account_id(account(predecessor))
            .signer_account_id(account(predecessor))
            .attached_deposit(deposit)
            .build(),
        test_vm_config(),
        RuntimeFeesConfig::test(),
        HashMap::default(),
        promise_results,
    );
}

fn token() -> OmniAddress {
    OmniAddress::Near(account(TOKEN))
}

fn factory() -> OmniAddress {
    OmniAddress::Eth(EvmAddress::from_str(FACTORY).unwrap())
}

fn prover(name: &str, usd_limit: u128) -> FastProverConfig {
    FastProverConfig {
        account_id: account(name),
        usd_limit: U128(usd_limit),
    }
}

/// Eth has fast provers `fast` (limit 100) and `safe` (limit 200). The relayer
/// has a storage balance. Transfers go from Eth to Solana.
fn contract() -> Contract {
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    let mut contract = Contract::new(account("mpc.testnet"), account("wnear.testnet"));
    contract.factories.insert(&ChainKind::Eth, &factory());
    contract.token_decimals.insert(
        &token(),
        &Decimals {
            decimals: 24,
            origin_decimals: 24,
        },
    );
    contract
        .locked_tokens
        .insert(&(ChainKind::Eth, account(TOKEN)), &1_000_000);
    contract
        .locked_tokens
        .insert(&(ChainKind::Sol, account(TOKEN)), &0);
    contract.set_fast_provers(
        ChainKind::Eth,
        vec![prover("fast", 100), prover("safe", 200)],
    );
    contract.set_token_prices(vec![(token(), Some(U128(PRICE_ONE_TO_ONE)))]);

    set_env(RELAYER, NearToken::from_near(1), vec![]);
    contract.storage_deposit(None);
    contract
}

fn message(origin_nonce: u64, amount: u128) -> InitTransferMessage {
    let recipient: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .unwrap();
    InitTransferMessage {
        origin_nonce,
        token: token(),
        amount: U128(amount),
        recipient: OmniAddress::Sol(recipient),
        fee: Fee::default(),
        sender: factory(),
        msg: String::new(),
        emitter_address: factory(),
    }
}

fn proven(message: InitTransferMessage) -> Vec<PromiseResult> {
    vec![PromiseResult::Successful(
        borsh::to_vec(&ProverResult::InitTransfer(message)).unwrap(),
    )]
}

fn id(origin_nonce: u64) -> TransferId {
    TransferId {
        origin_chain: ChainKind::Eth,
        origin_nonce,
    }
}

fn fin_fast(
    contract: &mut Contract,
    prover: &str,
    origin_nonce: u64,
    amount: u128,
) -> PromiseOrValue<Nonce> {
    set_env(
        RELAYER,
        NearToken::from_near(1),
        proven(message(origin_nonce, amount)),
    );
    contract.fin_transfer_fast_callback(&vec![], account(RELAYER), ChainKind::Eth, account(prover))
}

/// The normal `fin_transfer` with a proof from the secure prover.
fn confirm(contract: &mut Contract, message: InitTransferMessage) -> PromiseOrValue<Nonce> {
    set_env(RELAYER, NearToken::from_near(1), proven(message));
    contract.fin_transfer_callback(&vec![], account(RELAYER), ChainKind::Eth)
}

fn in_flight(contract: &Contract, prover: &str) -> u128 {
    contract
        .get_fast_in_flight_usd(ChainKind::Eth, account(prover))
        .0
}

fn relayer_available(contract: &Contract) -> NearToken {
    contract
        .storage_balance_of(&account(RELAYER))
        .unwrap()
        .available
}

/// Lets the same transfer be finalised again, as after a failed transfer to NEAR.
fn unfinalise(contract: &mut Contract, origin_nonce: u64) {
    contract.finalised_transfers.remove(&id(origin_nonce));
    contract.pending_transfers.remove(&id(origin_nonce));
}

#[test]
fn fin_transfer_fast_callback_uses_the_limit_and_charges_the_relayer() {
    let mut contract = contract();
    let available_before = relayer_available(&contract);

    assert!(matches!(
        fin_fast(&mut contract, "fast", 1, 60),
        PromiseOrValue::Value(_)
    ));

    assert!(contract.is_transfer_finalised(id(1)));
    assert_eq!(in_flight(&contract, "fast"), 60);
    let unconfirmed = contract.get_unconfirmed_transfer(id(1)).unwrap();
    assert_eq!(unconfirmed.prover_account_id, account("fast"));
    assert_eq!(unconfirmed.usd, U128(60));
    assert_eq!(unconfirmed.storage_owner, account(RELAYER));

    let charged = available_before.saturating_sub(relayer_available(&contract));
    assert!(!charged.is_zero());
    assert!(charged <= contract.required_balance_for_fast_transfer());
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVER_LIMIT_EXCEEDED")]
fn fin_transfer_fast_callback_over_the_limit_panics() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 101);
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVER_LIMIT_EXCEEDED")]
fn fin_transfer_fast_callback_counts_a_faster_prover_in_the_slower_limit() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    // `safe` has 200 - 60 = 140 left.
    let _ = fin_fast(&mut contract, "safe", 2, 140);
    // `fast` has 40 left, but `safe` none.
    let _ = fin_fast(&mut contract, "fast", 3, 1);
}

#[test]
#[should_panic(expected = "ERR_TOKEN_PRICE_NOT_SET")]
fn fin_transfer_fast_callback_without_a_token_price_panics() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_token_prices(vec![(token(), None)]);
    let _ = fin_fast(&mut contract, "fast", 1, 1);
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVER_NOT_REGISTERED")]
fn fin_transfer_fast_callback_with_an_unknown_prover_panics() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "stranger", 1, 1);
}

#[test]
fn fin_transfer_fast_callback_counts_a_retried_transfer_once() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    unfinalise(&mut contract, 1);

    let _ = fin_fast(&mut contract, "fast", 1, 60);

    assert_eq!(in_flight(&contract, "fast"), 60);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 1);
}

#[test]
#[should_panic(expected = "ERR_UNCONFIRMED_TRANSFER_MISMATCH")]
fn fin_transfer_fast_callback_rejects_another_transfer_with_an_unconfirmed_id() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    unfinalise(&mut contract, 1);
    let _ = fin_fast(&mut contract, "fast", 1, 61);
}

#[test]
fn fin_transfer_callback_of_a_fast_transfer_releases_the_limit_and_refunds_storage() {
    let mut contract = contract();
    let available_before = relayer_available(&contract);
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    assert!(!contract.is_transfer_confirmed(id(1)));

    assert!(matches!(
        confirm(&mut contract, message(1, 60)),
        PromiseOrValue::Value(0)
    ));

    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(contract.get_unconfirmed_transfer(id(1)), None);
    assert_eq!(relayer_available(&contract), available_before);
    assert!(contract.is_transfer_confirmed(id(1)));
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(100)),
        Some(account("fast"))
    );
}

#[test]
fn fin_transfer_callback_of_an_unfinalised_fast_transfer_releases_and_finalises() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    unfinalise(&mut contract, 1);

    assert!(matches!(
        confirm(&mut contract, message(1, 60)),
        PromiseOrValue::Value(_)
    ));

    assert_eq!(in_flight(&contract, "fast"), 0);
    assert!(contract.is_transfer_finalised(id(1)));
    assert!(contract.is_transfer_confirmed(id(1)));
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn fin_transfer_callback_with_another_message_keeps_the_limit() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    // Panics as a repeated finalisation; the reverted receipt keeps the limit.
    let _ = confirm(&mut contract, message(1, 59));
}

#[test]
fn fin_transfer_callback_with_another_message_does_not_release() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    set_env(RELAYER, NearToken::from_near(1), vec![]);

    assert!(!contract.confirm_fast_transfer(&message(1, 59)));

    assert_eq!(in_flight(&contract, "fast"), 60);
    assert!(!contract.is_transfer_confirmed(id(1)));
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn fin_transfer_callback_of_a_finalised_normal_transfer_panics() {
    let mut contract = contract();
    let _ = confirm(&mut contract, message(1, 60));
    assert!(contract.is_transfer_confirmed(id(1)));
    let _ = confirm(&mut contract, message(1, 60));
}

#[test]
#[should_panic(expected = "ERR_UNKNOWN_FACTORY")]
fn fin_transfer_callback_from_another_emitter_panics() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let mut forged = message(1, 60);
    forged.emitter_address = OmniAddress::Eth(
        EvmAddress::from_str("0x0000000000000000000000000000000000000002").unwrap(),
    );
    let _ = confirm(&mut contract, forged);
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn fin_transfer_fast_callback_of_a_finalised_transfer_does_not_release() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    // A fast retry is counted once and then fails as a repeat; it never confirms.
    let _ = fin_fast(&mut contract, "fast", 1, 60);
}

#[test]
fn is_transfer_confirmed_is_false_for_an_unknown_transfer() {
    let contract = contract();
    assert!(!contract.is_transfer_confirmed(id(1)));
}

#[test]
fn release_fast_transfers_releases_without_a_proof() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let _ = fin_fast(&mut contract, "safe", 2, 100);

    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    // Unknown ids are skipped.
    contract.release_fast_transfers(vec![id(1), id(2), id(3)]);

    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(in_flight(&contract, "safe"), 0);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 0);
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn release_fast_transfers_needs_a_role() {
    let mut contract = contract();
    set_env(RELAYER, NearToken::from_yoctonear(0), vec![]);
    contract.release_fast_transfers(vec![id(1)]);
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVER_HAS_UNCONFIRMED_USD")]
fn set_fast_provers_cannot_drop_a_prover_with_unconfirmed_usd() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_fast_provers(ChainKind::Eth, vec![prover("safe", 200)]);
}

#[test]
fn set_fast_provers_drops_a_prover_after_release() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.release_fast_transfers(vec![id(1)]);

    contract.set_fast_provers(ChainKind::Eth, vec![prover("safe", 200)]);
    assert_eq!(
        contract.get_fast_provers(ChainKind::Eth),
        vec![prover("safe", 200)]
    );

    contract.set_fast_provers(ChainKind::Eth, vec![]);
    assert!(contract.get_all_fast_provers().is_empty());
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVERS_LIMITS_DECREASE")]
fn set_fast_provers_with_decreasing_limits_panics() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_fast_provers(
        ChainKind::Eth,
        vec![prover("fast", 200), prover("safe", 100)],
    );
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVERS_DUPLICATE")]
fn set_fast_provers_with_a_duplicate_panics() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_fast_provers(
        ChainKind::Eth,
        vec![prover("fast", 100), prover("fast", 200)],
    );
}

#[test]
#[should_panic(expected = "ERR_TOKEN_PRICE_INVALID")]
fn set_token_prices_with_zero_panics() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_token_prices(vec![(token(), Some(U128(0)))]);
}

#[test]
fn get_fast_prover_picks_the_first_prover_whose_limits_fit() {
    let mut contract = contract();
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(100)),
        Some(account("fast"))
    );

    let _ = fin_fast(&mut contract, "fast", 1, 60);
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(40)),
        Some(account("fast"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(41)),
        Some(account("safe"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(140)),
        Some(account("safe"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(141)),
        None
    );
}

#[test]
fn get_fast_prover_without_a_price_or_fast_provers_is_none() {
    let contract = contract();
    assert_eq!(
        contract.get_fast_prover(
            ChainKind::Eth,
            OmniAddress::Near(account("other.testnet")),
            U128(1)
        ),
        None
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Base, token(), U128(1)),
        None
    );
}

#[test]
fn get_unconfirmed_transfers_pages_through_all() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 10);
    let _ = fin_fast(&mut contract, "fast", 2, 20);
    let _ = fin_fast(&mut contract, "safe", 3, 30);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 3);

    let all = contract.get_unconfirmed_transfers(None, None);
    assert_eq!(
        all.iter()
            .map(|(_, unconfirmed)| unconfirmed.usd.0)
            .collect::<Vec<_>>(),
        vec![10, 20, 30]
    );

    let page = contract.get_unconfirmed_transfers(Some(1), Some(1));
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].0, id(2));
    assert!(contract.get_unconfirmed_transfers(Some(5), None).is_empty());
}

#[test]
#[should_panic(expected = "Pausable: Method is paused")]
fn fin_transfer_fast_is_paused_with_fin_transfer() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.acl_grant_role(Role::PauseManager.into(), account(DAO));
    contract.acl_grant_role(Role::UnrestrictedRelayer.into(), account(RELAYER));
    contract.pa_pause_feature("fin_transfer".to_string());

    set_env(RELAYER, NearToken::from_near(1), vec![]);
    let _ = contract.fin_transfer_fast(
        FinTransferArgs {
            chain_kind: ChainKind::Eth,
            storage_deposit_actions: vec![],
            prover_args: vec![],
        },
        account("fast"),
    );
}

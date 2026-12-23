use std::any::Any;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::OnceLock;

use near_contract_standards::storage_management::StorageBalance;
use near_plugins::{AccessControllable, Pausable};
use near_sdk::json_types::{Base58CryptoHash, U128};
use near_sdk::test_utils::{get_logs, VMContextBuilder};
use near_sdk::{
    borsh, serde_json, test_vm_config, testing_env, AccountId, NearToken, PromiseOrValue,
    PromiseResult, RuntimeFeesConfig,
};
use omni_types::locker_args::{FinTransferArgs, StorageDepositAction};
use omni_types::prover_result::{InitTransferMessage, ProverResult};
use omni_types::sol_address::SolAddress;
use omni_types::{
    get_native_token_address, ChainKind, EvmAddress, Fee, Nonce, OmniAddress, TransferId,
    TransferMessage,
};

use crate::fast_prover::{content_hash, FastProverConfig};
use crate::storage::Decimals;
use crate::token_lock::LockAction;
use crate::{Contract, Role};

pub(super) const DAO: &str = "dao.testnet";
const RELAYER: &str = "relayer.testnet";
const FACTORY: &str = "0x1234567890123456789012345678901234567890";
const TOKEN: &str = "ft_contract.testnet";
const RECIPIENT: &str = "alice.testnet";
const PAUSER: &str = "pauser.testnet";
const LOCKED: u128 = 1_000_000;
/// The USD value equals the amount.
const PRICE_ONE_TO_ONE: u128 = 1_000_000_000_000_000_000_000_000;

/// Building the VM config is slow, and every `set_env` needs one. `Any`, because
/// near-sdk does not export its type.
pub(super) fn cached<T: Clone + Send + Sync + 'static>(build: fn() -> T) -> T {
    static CONFIG: OnceLock<Box<dyn Any + Send + Sync>> = OnceLock::new();
    CONFIG
        .get_or_init(|| Box::new(build()))
        .downcast_ref::<T>()
        .unwrap()
        .clone()
}

fn account(name: &str) -> AccountId {
    name.parse().unwrap()
}

pub(super) fn set_env(predecessor: &str, deposit: NearToken, promise_results: Vec<PromiseResult>) {
    testing_env!(
        VMContextBuilder::new()
            .predecessor_account_id(account(predecessor))
            .signer_account_id(account(predecessor))
            .attached_deposit(deposit)
            .build(),
        cached(test_vm_config),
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
/// has a storage balance. Transfers go from Eth to NEAR.
pub(super) fn contract() -> Contract {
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
        .insert(&(ChainKind::Eth, account(TOKEN)), &LOCKED);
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

/// Transfers with different amounts are different transfers.
pub(super) fn message(origin_nonce: u64, amount: u128) -> InitTransferMessage {
    InitTransferMessage {
        origin_nonce,
        token: token(),
        amount: U128(amount),
        recipient: OmniAddress::Near(account(RECIPIENT)),
        fee: Fee::default(),
        sender: factory(),
        msg: String::new(),
        emitter_address: factory(),
    }
}

pub(super) fn message_with_msg(origin_nonce: u64, amount: u128) -> InitTransferMessage {
    InitTransferMessage {
        msg: "call".to_string(),
        ..message(origin_nonce, amount)
    }
}

pub(super) fn hash(message: &InitTransferMessage) -> Base58CryptoHash {
    content_hash(message).into()
}

/// The proof, and the storage balances of the recipient and the relayer.
fn proven(message: InitTransferMessage) -> Vec<PromiseResult> {
    let storage_balance = serde_json::to_vec(&Some(StorageBalance {
        total: NearToken::from_near(1),
        available: NearToken::from_near(0),
    }))
    .unwrap();
    vec![
        PromiseResult::Successful(borsh::to_vec(&ProverResult::InitTransfer(message)).unwrap()),
        PromiseResult::Successful(storage_balance.clone()),
        PromiseResult::Successful(storage_balance),
    ]
}

fn storage_actions() -> Vec<StorageDepositAction> {
    [RECIPIENT, RELAYER]
        .map(|name| StorageDepositAction {
            token_id: account(TOKEN),
            account_id: account(name),
            storage_deposit_amount: None,
        })
        .to_vec()
}

pub(super) fn id(origin_nonce: u64) -> TransferId {
    TransferId {
        origin_chain: ChainKind::Eth,
        origin_nonce,
    }
}

pub(super) fn fin_fast_message(
    contract: &mut Contract,
    prover: &str,
    message: InitTransferMessage,
) -> PromiseOrValue<Nonce> {
    set_env(RELAYER, NearToken::from_near(1), proven(message));
    contract.fin_transfer_fast_callback(
        &storage_actions(),
        account(RELAYER),
        ChainKind::Eth,
        account(prover),
    )
}

fn fin_fast(
    contract: &mut Contract,
    prover: &str,
    origin_nonce: u64,
    amount: u128,
) -> PromiseOrValue<Nonce> {
    fin_fast_message(contract, prover, message(origin_nonce, amount))
}

/// The normal `fin_transfer` with a proof from the secure prover.
pub(super) fn secure(
    contract: &mut Contract,
    message: InitTransferMessage,
) -> PromiseOrValue<Nonce> {
    set_env(RELAYER, NearToken::from_near(1), proven(message));
    contract.fin_transfer_callback(&storage_actions(), account(RELAYER), ChainKind::Eth)
}

/// Asserts that the secure proof finalises the id without a payout.
fn secure_settles(contract: &mut Contract, message: InitTransferMessage) {
    let paid_before = paid_out(contract);
    let id = id(message.origin_nonce);
    assert!(matches!(
        secure(contract, message),
        PromiseOrValue::Value(0)
    ));
    assert_eq!(paid_out(contract), paid_before);
    assert!(contract.is_transfer_finalised(id));
}

/// Asserts that the secure proof finalises the id and pays.
fn secure_pays(contract: &mut Contract, message: InitTransferMessage) {
    let paid_before = paid_out(contract);
    let id = id(message.origin_nonce);
    let amount = message.amount.0;
    assert!(matches!(
        secure(contract, message),
        PromiseOrValue::Promise(_)
    ));
    assert_eq!(paid_out(contract), paid_before + amount);
    assert!(contract.is_transfer_finalised(id));
}

/// Everything paid out so far: each payout unlocks its amount.
pub(super) fn paid_out(contract: &Contract) -> u128 {
    LOCKED
        - contract
            .get_locked_tokens(ChainKind::Eth, account(TOKEN))
            .unwrap()
            .0
}

fn set_call_result(used: u128) {
    set_env(
        "contract.testnet",
        NearToken::from_yoctonear(0),
        vec![PromiseResult::Successful(
            serde_json::to_vec(&U128(used)).unwrap(),
        )],
    );
}

fn transfer_message(message: &InitTransferMessage) -> TransferMessage {
    TransferMessage {
        origin_nonce: message.origin_nonce,
        token: message.token.clone(),
        amount: message.amount,
        recipient: message.recipient.clone(),
        fee: message.fee.clone(),
        sender: message.sender.clone(),
        msg: message.msg.clone(),
        destination_nonce: 0,
        origin_transfer_id: None,
    }
}

fn unlocked(message: &InitTransferMessage) -> Vec<LockAction> {
    vec![LockAction::Unlocked {
        chain_kind: ChainKind::Eth,
        token_id: account(TOKEN),
        amount: message.amount.0,
    }]
}

/// The callback of a fast payout. `used` matters only for `ft_transfer_call`.
pub(super) fn resolve_fast_call(
    contract: &mut Contract,
    message: &InitTransferMessage,
    used: u128,
) {
    set_call_result(used);
    contract.fast_transfer_send_tokens_callback(
        transfer_message(message),
        &account(RELAYER),
        !message.msg.is_empty(),
        unlocked(message),
        content_hash(message),
    );
}

/// The callback of a payout through the secure prover.
pub(super) fn resolve_secure_call(
    contract: &mut Contract,
    message: &InitTransferMessage,
    used: u128,
) {
    set_call_result(used);
    contract.fin_transfer_send_tokens_callback(
        transfer_message(message),
        &account(RELAYER),
        !message.msg.is_empty(),
        &account(RELAYER),
        unlocked(message),
    );
}

pub(super) fn in_flight(contract: &Contract, prover: &str) -> u128 {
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

#[test]
fn fin_transfer_fast_callback_uses_the_limit_and_charges_the_relayer() {
    let mut contract = contract();
    let available_before = relayer_available(&contract);

    assert!(matches!(
        fin_fast(&mut contract, "fast", 1, 60),
        PromiseOrValue::Promise(_)
    ));

    // Only the secure prover finalises the id.
    assert!(!contract.is_transfer_finalised(id(1)));
    assert_eq!(
        contract.get_fast_transfer_hash(id(1)),
        Some(hash(&message(1, 60)))
    );
    assert_eq!(paid_out(&contract), 60);
    assert_eq!(in_flight(&contract, "fast"), 60);
    let unconfirmed = contract
        .get_unconfirmed_transfer(hash(&message(1, 60)))
        .unwrap();
    assert_eq!(unconfirmed.transfer_id, id(1));
    assert!(unconfirmed.paid);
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
#[should_panic(expected = "ERR_FAST_TRANSFER_RECIPIENT_NOT_NEAR")]
fn fin_transfer_fast_callback_to_another_chain_panics() {
    let mut contract = contract();
    let recipient: SolAddress = "2xNweLHLqbS9YpP3UyaPrxKqgqoC6yPBFyuLxA8qtgr4"
        .parse()
        .unwrap();
    let mut message = message(1, 60);
    message.recipient = OmniAddress::Sol(recipient);
    let _ = fin_fast_message(&mut contract, "fast", message);
}

#[test]
fn fin_transfer_fast_callback_counts_the_native_fee() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    let native = get_native_token_address(ChainKind::Eth).unwrap();
    contract.set_token_prices(vec![(native, Some(U128(PRICE_ONE_TO_ONE)))]);

    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(60), U128(41)),
        Some(account("safe"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(60), U128(40)),
        Some(account("fast"))
    );
}

#[test]
#[should_panic(expected = "ERR_TOKEN_PRICE_NOT_SET")]
fn fin_transfer_fast_callback_with_an_unpriced_native_fee_panics() {
    let mut contract = contract();
    let mut message = message(1, 60);
    message.fee.native_fee = U128(1);
    let _ = fin_fast_message(&mut contract, "fast", message);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_ALREADY_PAID")]
fn fin_transfer_fast_callback_pays_an_id_once() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let _ = fin_fast(&mut contract, "fast", 1, 30);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_SAME_CONTENT_UNCONFIRMED")]
fn fin_transfer_fast_callback_pays_the_same_content_once() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 30);
    let _ = fin_fast(&mut contract, "safe", 2, 30);
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn fin_transfer_fast_callback_of_a_finalised_transfer_panics() {
    let mut contract = contract();
    secure_pays(&mut contract, message(1, 60));
    let _ = fin_fast(&mut contract, "fast", 1, 60);
}

#[test]
fn secure_proof_settles_a_fast_transfer_and_refunds_storage() {
    let mut contract = contract();
    let available_before = relayer_available(&contract);
    let _ = fin_fast(&mut contract, "fast", 1, 60);

    secure_settles(&mut contract, message(1, 60));

    assert_eq!(paid_out(&contract), 60);
    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 0);
    assert_eq!(contract.get_fast_transfer_hash(id(1)), None);
    assert!(relayer_available(&contract) >= available_before);
}

#[test]
fn reordered_transfers_are_paid_once_if_one_was_fast() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);

    // The reorg swapped the nonces of 60 and 70.
    secure_settles(&mut contract, message(2, 60));
    secure_pays(&mut contract, message(1, 70));

    assert_eq!(paid_out(&contract), 130);
    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 0);
    assert_eq!(contract.get_fast_transfer_hash(id(1)), None);
}

#[test]
fn reordered_transfers_are_paid_once_if_both_were_fast() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let _ = fin_fast(&mut contract, "safe", 2, 70);

    secure_settles(&mut contract, message(1, 70));
    secure_settles(&mut contract, message(2, 60));

    assert_eq!(paid_out(&contract), 130);
    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(in_flight(&contract, "safe"), 0);
}

#[test]
fn equal_transfers_are_all_paid() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);

    // Two real deposits, the second one proven first.
    secure_settles(&mut contract, message(2, 60));
    secure_pays(&mut contract, message(1, 60));

    assert_eq!(paid_out(&contract), 120);
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn repeated_secure_proof_does_not_settle_another_advance() {
    let mut contract = contract();
    secure_pays(&mut contract, message(1, 60));
    let _ = fin_fast(&mut contract, "fast", 2, 60);
    // The same content, but this deposit was already used.
    let _ = secure(&mut contract, message(1, 60));
}

/// The same event parsed differently, or the amount changed by a reorg.
#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_CONFLICT")]
fn secure_proof_of_other_content_under_a_fast_id_is_not_paid() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let _ = secure(&mut contract, message(1, 59));
}

#[test]
fn dao_finalises_a_conflicting_id_without_a_payout() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);

    // `fin_transfer_as_dao` calls the same callback, with the message that the
    // fast prover saw.
    secure_settles(&mut contract, message(1, 60));

    assert_eq!(paid_out(&contract), 60);
    assert_eq!(in_flight(&contract, "fast"), 0);
}

#[test]
fn conflicting_transfer_is_paid_after_the_lost_one_is_released() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);

    // The reorg dropped 60, and 70 took its nonce.
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.release_fast_transfers(vec![hash(&message(1, 60))]);

    secure_pays(&mut contract, message(1, 70));
    assert_eq!(event_names(), vec!["FastTransferReorgedEvent"]);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 1);
}

#[test]
fn later_payout_of_the_same_content_is_not_a_conflict() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    secure_settles(&mut contract, message(2, 60));
    let _ = fin_fast(&mut contract, "fast", 3, 60);

    // Id 1 still has the fast record of 60, but its payout is settled.
    secure_pays(&mut contract, message(1, 70));
}

/// The names of the bridge events since the last `set_env`.
fn event_names() -> Vec<String> {
    get_logs()
        .iter()
        .filter_map(|log| serde_json::from_str::<serde_json::Value>(log).ok())
        .filter_map(|event| Some(event.as_object()?.keys().next()?.clone()))
        .collect()
}

#[test]
fn events_of_a_settled_fast_transfer() {
    let mut contract = contract();
    let transfer = message_with_msg(1, 60);

    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    assert!(event_names().is_empty());
    resolve_fast_call(&mut contract, &transfer, 60);
    assert_eq!(event_names(), vec!["FastFinTransferEvent"]);

    // The final event has the final nonce.
    secure_settles(&mut contract, message_with_msg(2, 60));
    assert_eq!(
        event_names(),
        vec!["FastTransferConfirmedEvent", "FinTransferEvent"]
    );
    let event: serde_json::Value = serde_json::from_str(&get_logs()[1]).unwrap();
    assert_eq!(
        event["FinTransferEvent"]["transfer_message"],
        serde_json::to_value(transfer_message(&message_with_msg(2, 60))).unwrap()
    );
}

#[test]
fn events_of_a_refused_fast_transfer() {
    let mut contract = contract();
    let transfer = message_with_msg(1, 60);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    resolve_fast_call(&mut contract, &transfer, 0);
    assert_eq!(event_names(), vec!["FailedFastFinTransferEvent"]);
}

#[test]
fn events_of_a_secure_transfer_are_unchanged() {
    let mut contract = contract();
    let transfer = message_with_msg(1, 60);
    secure_pays(&mut contract, transfer.clone());
    resolve_secure_call(&mut contract, &transfer, 0);
    assert_eq!(event_names(), vec!["FailedFinTransferEvent"]);

    secure_pays(&mut contract, transfer.clone());
    resolve_secure_call(&mut contract, &transfer, 60);
    assert_eq!(event_names(), vec!["FinTransferEvent"]);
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
    let _ = secure(&mut contract, forged);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_IN_PROGRESS")]
fn secure_proof_waits_for_the_result_of_a_fast_call() {
    let mut contract = contract();
    let _ = fin_fast_message(&mut contract, "fast", message_with_msg(1, 60));
    let _ = secure(&mut contract, message_with_msg(1, 60));
}

#[test]
fn accepted_fast_call_is_settled() {
    let mut contract = contract();
    let transfer = message_with_msg(1, 60);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    resolve_fast_call(&mut contract, &transfer, 60);

    secure_settles(&mut contract, transfer);
    assert_eq!(in_flight(&contract, "fast"), 0);
}

#[test]
fn refused_fast_call_leaves_no_advance() {
    let mut contract = contract();
    let transfer = message_with_msg(1, 60);
    let available_before = relayer_available(&contract);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    resolve_fast_call(&mut contract, &transfer, 0);

    assert_eq!(paid_out(&contract), 0);
    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 0);
    assert_eq!(contract.get_fast_transfer_hash(id(1)), None);
    assert!(relayer_available(&contract) >= available_before);

    secure_pays(&mut contract, transfer);
}

#[test]
fn release_fast_transfers_frees_the_limit_but_keeps_the_advance() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let _ = fin_fast(&mut contract, "safe", 2, 100);

    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    // Unknown hashes are skipped, and a repeated one releases once.
    contract.release_fast_transfers(vec![
        hash(&message(1, 60)),
        hash(&message(1, 60)),
        hash(&message(3, 1)),
    ]);
    assert_eq!(event_names(), vec!["FastTransferReleasedEvent"]);

    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(in_flight(&contract, "safe"), 100);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 2);

    // It was not dropped after all.
    secure_settles(&mut contract, message(5, 60));
    assert_eq!(in_flight(&contract, "safe"), 100);
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn release_fast_transfers_needs_a_role() {
    let mut contract = contract();
    set_env(RELAYER, NearToken::from_yoctonear(0), vec![]);
    contract.release_fast_transfers(vec![hash(&message(1, 60))]);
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
    contract.release_fast_transfers(vec![hash(&message(1, 60))]);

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
        contract.get_fast_prover(ChainKind::Eth, token(), U128(100), U128(0)),
        Some(account("fast"))
    );

    let _ = fin_fast(&mut contract, "fast", 1, 60);
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(40), U128(0)),
        Some(account("fast"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(41), U128(0)),
        Some(account("safe"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(140), U128(0)),
        Some(account("safe"))
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Eth, token(), U128(141), U128(0)),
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
            U128(1),
            U128(0)
        ),
        None
    );
    assert_eq!(
        contract.get_fast_prover(ChainKind::Base, token(), U128(1), U128(0)),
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
    assert_eq!(page[0].1.transfer_id, id(2));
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

/// Pauses as an account that only has the `FastTransferPauser` role.
fn pause_fast(contract: &mut Contract, chain_kinds: Option<Vec<ChainKind>>) {
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.acl_grant_role(Role::FastTransferPauser.into(), account(PAUSER));
    set_env(PAUSER, NearToken::from_yoctonear(0), vec![]);
    contract.pause_fast_transfers(chain_kinds);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFERS_PAUSED")]
fn paused_fast_transfers_reject_new_transfers() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.acl_grant_role(Role::UnrestrictedRelayer.into(), account(RELAYER));
    pause_fast(&mut contract, Some(vec![ChainKind::Eth]));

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

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFERS_PAUSED")]
fn paused_fast_transfers_stop_a_transfer_being_verified() {
    let mut contract = contract();
    pause_fast(&mut contract, Some(vec![ChainKind::Eth]));
    let _ = fin_fast(&mut contract, "fast", 1, 60);
}

#[test]
fn secure_prover_works_while_fast_transfers_are_paused() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    let transfer = message_with_msg(2, 30);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    pause_fast(&mut contract, None);

    // The result of a call that has already started is still recorded.
    resolve_fast_call(&mut contract, &transfer, 30);
    secure_settles(&mut contract, transfer);
    secure_settles(&mut contract, message(1, 60));
    secure_pays(&mut contract, message(3, 70));
    assert_eq!(in_flight(&contract, "fast"), 0);
}

#[test]
fn pause_fast_transfers_is_per_chain_and_dao_unpauses() {
    let mut contract = contract();
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.set_fast_provers(ChainKind::Base, vec![prover("fast", 100)]);
    let fast_prover = |contract: &Contract, chain_kind| {
        contract.get_fast_prover(chain_kind, token(), U128(1), U128(0))
    };

    pause_fast(&mut contract, Some(vec![ChainKind::Eth]));
    assert_eq!(fast_prover(&contract, ChainKind::Eth), None);
    assert_eq!(
        fast_prover(&contract, ChainKind::Base),
        Some(account("fast"))
    );

    // Without a list: all chains with fast provers.
    pause_fast(&mut contract, None);
    assert_eq!(
        contract.get_paused_fast_transfer_chains(),
        vec![ChainKind::Eth, ChainKind::Base]
    );

    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.unpause_fast_transfers(Some(vec![ChainKind::Eth]));
    assert_eq!(
        fast_prover(&contract, ChainKind::Eth),
        Some(account("fast"))
    );
    assert_eq!(fast_prover(&contract, ChainKind::Base), None);

    contract.unpause_fast_transfers(None);
    assert!(contract.get_paused_fast_transfer_chains().is_empty());
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn pause_fast_transfers_needs_a_role() {
    let mut contract = contract();
    set_env(RELAYER, NearToken::from_yoctonear(0), vec![]);
    contract.pause_fast_transfers(None);
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn fast_transfer_pauser_cannot_unpause() {
    let mut contract = contract();
    pause_fast(&mut contract, None);
    contract.unpause_fast_transfers(None);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_MSG_TOO_LONG")]
fn fin_transfer_fast_callback_with_a_long_msg_panics() {
    let mut contract = contract();
    let mut transfer = message(1, 60);
    transfer.msg = "a".repeat(1025);
    let _ = fin_fast_message(&mut contract, "fast", transfer);
}

/// The mocked VM enforces the log limit.
fn finish_call_with_the_longest_msg(used: u128) {
    let mut contract = contract();
    let mut transfer = message(1, 60);
    // Each byte takes 6 in JSON.
    transfer.msg = "\u{1}".repeat(1024);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    resolve_fast_call(&mut contract, &transfer, used);
}

#[test]
fn accepted_call_with_the_longest_msg_fits_the_log_limit() {
    finish_call_with_the_longest_msg(60);
}

#[test]
fn refused_call_with_the_longest_msg_fits_the_log_limit() {
    finish_call_with_the_longest_msg(0);
}

/// A fast `ft_transfer_call` whose callback failed.
fn contract_with_a_stuck_call(transfer: &InitTransferMessage) -> Contract {
    let mut contract = contract();
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract
}

#[test]
fn resolve_fast_transfer_as_paid_lets_the_secure_prover_settle() {
    let mut transfer = message_with_msg(1, 60);
    transfer.fee.fee = U128(5);
    let mut contract = contract_with_a_stuck_call(&transfer);

    contract.resolve_fast_transfer(transfer.clone(), true);

    // The fee that the callback did not pay.
    let receipts = near_sdk::test_utils::get_created_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].receiver_id, account(TOKEN));

    assert_eq!(paid_out(&contract), 60);
    secure_settles(&mut contract, transfer);
    assert_eq!(in_flight(&contract, "fast"), 0);
}

#[test]
fn resolve_fast_transfer_as_not_paid_lets_the_secure_prover_pay() {
    let transfer = message_with_msg(1, 60);
    let mut contract = contract_with_a_stuck_call(&transfer);

    // The nonce of the message does not matter.
    contract.resolve_fast_transfer(message_with_msg(7, 60), false);

    assert_eq!(paid_out(&contract), 0);
    assert_eq!(in_flight(&contract, "fast"), 0);
    assert_eq!(contract.get_unconfirmed_transfers_count(), 0);
    assert_eq!(contract.get_fast_transfer_hash(id(1)), None);
    secure_pays(&mut contract, transfer);
    assert_eq!(paid_out(&contract), 60);
}

#[test]
fn resolve_fast_transfer_as_not_paid_does_not_lock_an_untracked_token() {
    let transfer = message_with_msg(1, 60);
    let mut contract = contract();
    let key = (ChainKind::Eth, account(TOKEN));
    contract.locked_tokens.remove(&key);
    let _ = fin_fast_message(&mut contract, "fast", transfer.clone());
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);

    contract.resolve_fast_transfer(transfer, false);

    assert_eq!(contract.locked_tokens.get(&key), None);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_NOT_IN_PROGRESS")]
fn resolve_fast_transfer_of_a_paid_transfer_panics() {
    let mut contract = contract();
    let _ = fin_fast(&mut contract, "fast", 1, 60);
    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
    contract.resolve_fast_transfer(message(1, 60), false);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_NOT_IN_PROGRESS")]
fn resolve_fast_transfer_of_an_unknown_transfer_panics() {
    let mut contract = contract_with_a_stuck_call(&message_with_msg(1, 60));
    contract.resolve_fast_transfer(message_with_msg(1, 61), true);
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn resolve_fast_transfer_needs_the_dao_role() {
    let transfer = message_with_msg(1, 60);
    let mut contract = contract_with_a_stuck_call(&transfer);
    contract.acl_grant_role(Role::LimitReleaser.into(), account(RELAYER));
    set_env(RELAYER, NearToken::from_yoctonear(0), vec![]);
    contract.resolve_fast_transfer(transfer, true);
}

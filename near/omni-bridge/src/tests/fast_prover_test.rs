use std::any::Any;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::str::FromStr;
use std::sync::OnceLock;

use near_contract_standards::storage_management::StorageBalance;
use near_plugins::AccessControllable;
use near_sdk::json_types::U128;
use near_sdk::test_utils::{get_logs, VMContextBuilder};
use near_sdk::{
    borsh, mock, serde_json, test_vm_config, testing_env, AccountId, MockedBlockchain, NearToken,
    PromiseOrValue, PromiseResult, RuntimeFeesConfig,
};
use omni_types::locker_args::StorageDepositAction;
use omni_types::prover_result::{InitTransferMessage, ProverResult};
use omni_types::{
    get_native_token_address, ChainKind, EvmAddress, Fee, OmniAddress, TransferId, TransferMessage,
};

use crate::storage::Decimals;
use crate::token_lock::LockAction;
use crate::{Contract, Role};

const DAO: &str = "dao.testnet";
const RELAYER: &str = "relayer.testnet";
const PAUSER: &str = "pauser.testnet";
const RECIPIENT: &str = "alice.testnet";
const TOKEN: &str = "token.testnet";
const LOCKED: u128 = 1_000_000;
const PRICE_ONE: u128 = 1_000_000_000_000_000_000_000_000;

/// Building the VM config is slow, and every `set_env` needs one. `Any`, because
/// near-sdk does not export its type.
fn cached<T: Clone + Send + Sync + 'static>(build: fn() -> T) -> T {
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

fn set_env(predecessor: &str, promise_results: Vec<PromiseResult>) {
    testing_env!(
        VMContextBuilder::new()
            .predecessor_account_id(account(predecessor))
            .signer_account_id(account(predecessor))
            .attached_deposit(NearToken::from_near(1))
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
    OmniAddress::Eth(EvmAddress::from_str("0x1234567890123456789012345678901234567890").unwrap())
}

/// The limit is 100 USD units, and the token costs 1.
fn contract() -> Contract {
    set_env(DAO, vec![]);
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
    contract.acl_grant_role(Role::FastTransferPauser.into(), account(PAUSER));
    contract.set_fast_prover(ChainKind::Eth, account("fast.testnet"));
    contract.set_fast_limit(U128(100));
    contract.set_fast_price(token(), Some(U128(PRICE_ONE)));
    set_env(RELAYER, vec![]);
    contract.storage_deposit(None);
    contract
}

/// Transfers with different amounts are different transfers.
fn message(origin_nonce: u64, amount: u128) -> InitTransferMessage {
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

/// Goes through `ft_transfer_call`.
fn call_message(origin_nonce: u64, amount: u128) -> InitTransferMessage {
    InitTransferMessage {
        msg: "call".to_string(),
        ..message(origin_nonce, amount)
    }
}

fn id(origin_nonce: u64) -> TransferId {
    TransferId {
        origin_chain: ChainKind::Eth,
        origin_nonce,
    }
}

fn storage_actions() -> Vec<StorageDepositAction> {
    vec![StorageDepositAction {
        token_id: account(TOKEN),
        account_id: account(RECIPIENT),
        storage_deposit_amount: None,
    }]
}

fn set_proof(message: &InitTransferMessage) {
    let proof = ProverResult::InitTransfer(message.clone());
    let storage = StorageBalance {
        total: NearToken::from_near(1),
        available: NearToken::from_near(0),
    };
    set_env(
        RELAYER,
        vec![
            PromiseResult::Successful(borsh::to_vec(&proof).unwrap()),
            PromiseResult::Successful(serde_json::to_vec(&Some(storage)).unwrap()),
        ],
    );
}

fn fast(contract: &mut Contract, message: &InitTransferMessage) {
    set_proof(message);
    let _ =
        contract.fin_transfer_fast_callback(&storage_actions(), account(RELAYER), ChainKind::Eth);
}

/// `fin_transfer`, or `fin_transfer_as_dao`. Returns whether it paid.
fn secure(contract: &mut Contract, message: &InitTransferMessage) -> bool {
    set_proof(message);
    let result =
        contract.fin_transfer_callback(&storage_actions(), account(RELAYER), ChainKind::Eth);
    assert!(contract.is_transfer_finalised(id(message.origin_nonce)));
    matches!(result, PromiseOrValue::Promise(_))
}

/// The callback of a payout.
fn finish(contract: &mut Contract, is_fast: bool, message: &InitTransferMessage, kept: bool) {
    let used = U128(if kept { message.amount.0 } else { 0 });
    set_env(
        "bridge.testnet",
        vec![PromiseResult::Successful(
            serde_json::to_vec(&used).unwrap(),
        )],
    );
    let is_call = !message.msg.is_empty();
    let relayer = account(RELAYER);
    let lock_actions = vec![LockAction::Unlocked {
        chain_kind: ChainKind::Eth,
        token_id: account(TOKEN),
        amount: message.amount.0,
    }];
    let message = TransferMessage {
        origin_nonce: message.origin_nonce,
        token: message.token.clone(),
        amount: message.amount,
        recipient: message.recipient.clone(),
        fee: message.fee.clone(),
        sender: message.sender.clone(),
        msg: message.msg.clone(),
        destination_nonce: 0,
        origin_transfer_id: None,
    };
    if is_fast {
        contract.fast_transfer_send_tokens_callback(
            message,
            &relayer,
            is_call,
            &relayer,
            &lock_actions,
        );
    } else {
        contract.fin_transfer_send_tokens_callback(
            message,
            &relayer,
            is_call,
            &relayer,
            lock_actions,
        );
    }
}

fn used(contract: &Contract) -> u128 {
    contract.get_fast_limit().1 .0
}

/// Everything paid out so far: each payout unlocks its amount.
fn paid_out(contract: &Contract) -> u128 {
    LOCKED
        - contract
            .get_locked_tokens(ChainKind::Eth, account(TOKEN))
            .unwrap()
            .0
}

#[test]
fn secure_proof_confirms_a_fast_payout() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));
    assert_eq!((paid_out(&contract), used(&contract)), (60, 60));
    assert_eq!(contract.get_fast_advances(0, 10), vec![id(1)]);

    assert!(!secure(&mut contract, &message(1, 60)));
    assert_eq!((paid_out(&contract), used(&contract)), (60, 0));
    assert!(contract.get_fast_advances(0, 10).is_empty());
}

#[test]
fn reordered_deposits_are_both_paid_once() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));

    // The reorg swapped the nonces of 60 and 70.
    assert!(!secure(&mut contract, &message(2, 60)));
    assert!(secure(&mut contract, &message(1, 70)));
    assert_eq!((paid_out(&contract), used(&contract)), (130, 0));
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn other_content_under_a_held_nonce_is_not_paid() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));
    secure(&mut contract, &message(1, 59));
}

#[test]
fn dao_frees_the_nonce_of_a_lost_deposit() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));

    // `fin_transfer_as_dao` of the lost deposit under a nonce that does not exist.
    assert!(!secure(&mut contract, &message(u64::MAX, 60)));
    assert_eq!(used(&contract), 0);
    assert!(secure(&mut contract, &message(1, 70)));
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_NOT_CONFIRMED")]
fn same_content_is_not_paid_fast_twice() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 10));
    fast(&mut contract, &message(2, 10));
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn finalised_transfer_is_not_paid_fast() {
    let mut contract = contract();
    secure(&mut contract, &message(1, 60));
    fast(&mut contract, &message(1, 60));
}

#[test]
#[should_panic(expected = "ERR_FAST_LIMIT_EXCEEDED")]
fn fast_payouts_are_limited() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));
    fast(&mut contract, &message(2, 41));
}

#[test]
#[should_panic(expected = "ERR_FAST_LIMIT_EXCEEDED")]
fn native_fee_uses_the_same_limit() {
    let mut contract = contract();
    set_env(DAO, vec![]);
    let native_token = get_native_token_address(ChainKind::Eth).unwrap();
    contract.set_fast_price(native_token, Some(U128(2 * PRICE_ONE)));
    let mut message = message(1, 60);
    message.fee.native_fee = U128(21);
    fast(&mut contract, &message);
}

#[test]
#[should_panic(expected = "ERR_FAST_PRICE_NOT_SET")]
fn token_without_a_price_is_not_paid_fast() {
    let mut contract = contract();
    set_env(DAO, vec![]);
    contract.set_fast_price(token(), None);
    fast(&mut contract, &message(1, 60));
}

#[test]
fn price_change_does_not_affect_open_advances() {
    let mut contract = contract();
    fast(&mut contract, &message(1, 60));
    set_env(DAO, vec![]);
    contract.set_fast_price(token(), Some(U128(3 * PRICE_ONE)));
    secure(&mut contract, &message(1, 60));
    assert_eq!(used(&contract), 0);
}

#[test]
#[should_panic(expected = "ERR_FAST_TRANSFER_RECIPIENT_NOT_NEAR")]
fn fast_payout_to_another_chain_panics() {
    let mut message = message(1, 60);
    message.recipient = factory();
    fast(&mut contract(), &message);
}

#[test]
#[should_panic(expected = "ERR_FAST_PROVER_NOT_SET")]
fn pauser_stops_fast_payouts() {
    let mut contract = contract();
    set_env(PAUSER, vec![]);
    contract.disable_fast_prover(ChainKind::Eth);
    fast(&mut contract, &message(1, 60));
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn pauser_cannot_set_a_fast_prover() {
    let mut contract = contract();
    set_env(PAUSER, vec![]);
    contract.set_fast_prover(ChainKind::Eth, account("fast.testnet"));
}

#[test]
fn refused_fast_payout_can_be_paid_again() {
    let mut contract = contract();
    let message = call_message(1, 60);
    fast(&mut contract, &message);
    finish(&mut contract, true, &message, false);
    assert_eq!((paid_out(&contract), used(&contract)), (0, 0));
    assert!(secure(&mut contract, &message));
}

#[test]
#[should_panic(expected = "ERR_TRANSFER_ALREADY_FINALISED")]
fn late_refusal_does_not_free_a_nonce_of_another_deposit() {
    let mut contract = contract();
    let message = call_message(1, 60);
    fast(&mut contract, &message);
    // The recipient delays the call until after a reorg is final.
    secure(&mut contract, &call_message(2, 60));
    secure(&mut contract, &call_message(1, 70));
    finish(&mut contract, true, &message, false);
    secure(&mut contract, &call_message(1, 70));
}

// Random histories of a source chain with reorgs that reorder the deposits. After
// every step there must not be more payouts than deposits.

const HISTORIES: u64 = 400;
const THREADS: u64 = 4;
const STEPS: usize = 90;
const DEPOSITS: usize = 6;
const KINDS: usize = 4;

fn deposit(kind: usize, nonce: usize) -> InitTransferMessage {
    let nonce = nonce as u64;
    match kind {
        0 => message(nonce, 10),
        1 => message(nonce, 11),
        2 => call_message(nonce, 12),
        _ => call_message(nonce, 13),
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((x ^ (x >> 31)) % limit as u64) as usize
    }

    fn shuffled(&mut self, items: &[usize]) -> Vec<usize> {
        let mut items = items.to_vec();
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
        items
    }

    fn take<T>(&mut self, items: &mut Vec<T>) -> Option<T> {
        (!items.is_empty()).then(|| items.swap_remove(self.below(items.len())))
    }
}

/// A receipt: a panic reverts the state, as on chain.
fn receipt<R>(contract: &mut Contract, call: impl FnOnce(&mut Contract) -> R) -> Option<R> {
    let state = borsh::to_vec(contract).unwrap();
    let storage = mock::with_mocked_blockchain(MockedBlockchain::take_storage);
    set_storage(storage.clone());

    let result = catch_unwind(AssertUnwindSafe(|| call(contract))).ok();
    if result.is_none() {
        set_storage(storage);
        *contract = borsh::from_slice(&state).unwrap();
    }
    result
}

fn set_storage(storage: HashMap<Vec<u8>, Vec<u8>>) {
    near_sdk::env::set_blockchain_interface(MockedBlockchain::new(
        VMContextBuilder::new().build(),
        cached(test_vm_config),
        RuntimeFeesConfig::test(),
        vec![],
        storage,
        HashMap::default(),
        None,
    ));
}

/// A payout whose callback has not run.
struct Payout {
    is_fast: bool,
    kind: usize,
    message: InitTransferMessage,
}

struct History {
    random: Random,
    contract: Contract,
    /// Kinds of the deposits by nonce: two forks and the final chain.
    forks: [Vec<usize>; 3],
    /// Payouts that the recipients have or may still keep.
    paid: [usize; KINDS],
    /// Deposits that will not be paid: the recipient refused the tokens after the
    /// deposit was confirmed, or the callback of the refusal failed.
    refused: [usize; KINDS],
    not_reverted: u128,
    running: Vec<Payout>,
    /// What the fast prover paid under each nonce last.
    fast_kinds: HashMap<u64, usize>,
    secure_started: bool,
    /// `FinTransferEvent`s by nonce.
    final_events: [usize; DEPOSITS],
}

impl History {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let last: Vec<usize> = (0..DEPOSITS).map(|_| random.below(KINDS)).collect();
        Self {
            forks: [random.shuffled(&last), random.shuffled(&last), last],
            random,
            contract: contract(),
            paid: [0; KINDS],
            refused: [0; KINDS],
            not_reverted: 0,
            running: vec![],
            fast_kinds: HashMap::new(),
            secure_started: false,
            final_events: [0; DEPOSITS],
        }
    }

    fn receipt<R>(&mut self, call: impl FnOnce(&mut Contract) -> R) -> Option<R> {
        let result = receipt(&mut self.contract, call)?;
        for log in get_logs() {
            let event: serde_json::Value = serde_json::from_str(&log).unwrap_or_default();
            if let Some(event) = event.get("FinTransferEvent") {
                let nonce = event["transfer_message"]["origin_nonce"].as_u64().unwrap();
                self.final_events[usize::try_from(nonce).unwrap()] += 1;
            }
        }
        Some(result)
    }

    fn deposits(&self, kind: usize) -> usize {
        self.forks[2].iter().filter(|&&other| other == kind).count()
    }

    fn fast(&mut self, fork: usize, nonce: usize) {
        let kind = self.forks[fork][nonce];
        let message = deposit(kind, nonce);
        if self.receipt(|contract| fast(contract, &message)).is_some() {
            self.fast_kinds.insert(message.origin_nonce, kind);
            self.start(true, kind, message);
        }
    }

    fn secure(&mut self, kind: usize, nonce: usize) {
        self.secure_started = true;
        let message = deposit(kind, nonce);
        if self.receipt(|contract| secure(contract, &message)) == Some(true) {
            self.start(false, kind, message);
        }
    }

    fn start(&mut self, is_fast: bool, kind: usize, message: InitTransferMessage) {
        self.paid[kind] += 1;
        self.running.push(Payout {
            is_fast,
            kind,
            message,
        });
    }

    /// `kept` is always true for a plain transfer.
    fn finish(&mut self, payout: &Payout, kept: bool) {
        let open = self.contract.get_fast_advances(0, 100).len();
        self.receipt(|contract| finish(contract, payout.is_fast, &payout.message, kept))
            .unwrap();
        if !kept {
            self.paid[payout.kind] -= 1;
            if payout.is_fast && self.contract.get_fast_advances(0, 100).len() == open {
                self.refused[payout.kind] += 1;
            }
        }
    }

    fn step(&mut self, step: usize) {
        let fork = (step * 6 / STEPS).min(2);
        let nonce = self.random.below(DEPOSITS);
        match self.random.below(11) {
            0..=3 => {
                // A proof from before the last reorg may still be on its way.
                let late = !self.secure_started && self.random.below(3) == 0;
                self.fast(if late { fork.saturating_sub(1) } else { fork }, nonce);
            }
            4..=6 if fork == 2 => self.secure(self.forks[2][nonce], nonce),
            7 | 8 => {
                if let Some(payout) = self.random.take(&mut self.running) {
                    let kept = payout.message.msg.is_empty() || self.random.below(2) == 0;
                    self.finish(&payout, kept);
                }
            }
            9 => {
                // The callback of a fast payout fails.
                if let Some(payout) = self.random.take(&mut self.running) {
                    if !payout.is_fast {
                        self.running.push(payout);
                    } else if !payout.message.msg.is_empty() && self.random.below(2) == 0 {
                        self.paid[payout.kind] -= 1;
                        self.refused[payout.kind] += 1;
                        self.not_reverted += payout.message.amount.0;
                    }
                }
            }
            10 => {
                let disable = self.random.below(2) == 0;
                self.receipt(|contract| {
                    set_env(DAO, vec![]);
                    if disable {
                        contract.disable_fast_prover(ChainKind::Eth);
                    } else {
                        contract.set_fast_prover(ChainKind::Eth, account("fast.testnet"));
                    }
                })
                .unwrap();
            }
            _ => {}
        }
        self.assert_no_double_spend();
    }

    fn assert_no_double_spend(&self) {
        for kind in 0..KINDS {
            assert!(
                self.paid[kind] + self.refused[kind] <= self.deposits(kind),
                "double spend of {kind}: {:?}, forks {:?}",
                self.paid,
                self.forks
            );
        }
    }

    /// Everything arrives. The advances that hold the nonces of each other wait for
    /// the DAO, which confirms them as the fast prover saw them.
    fn complete(&mut self) {
        for round in 0..2 * DEPOSITS {
            while let Some(payout) = self.running.pop() {
                self.finish(&payout, true);
            }
            if round == DEPOSITS {
                for id in self.contract.get_fast_advances(0, 100) {
                    let kind = self.fast_kinds[&id.origin_nonce];
                    self.secure(kind, usize::try_from(id.origin_nonce).unwrap());
                }
            }
            for nonce in 0..DEPOSITS {
                self.secure(self.forks[2][nonce], nonce);
                self.assert_no_double_spend();
            }
        }
        while let Some(payout) = self.running.pop() {
            self.finish(&payout, true);
        }

        let mut amount = self.not_reverted;
        for kind in 0..KINDS {
            assert_eq!(self.paid[kind] + self.refused[kind], self.deposits(kind));
            amount += self.paid[kind] as u128 * deposit(kind, 0).amount.0;
        }
        assert_eq!(paid_out(&self.contract), amount);
        assert_eq!(used(&self.contract), 0);
        assert!(self.contract.get_fast_advances(0, 100).is_empty());
        assert_eq!(self.final_events, [1; DEPOSITS]);
    }
}

#[test]
fn random_reorgs_never_pay_twice() {
    std::thread::scope(|scope| {
        for first in 0..THREADS {
            scope.spawn(move || {
                for seed in (first..HISTORIES).step_by(usize::try_from(THREADS).unwrap()) {
                    println!("history {seed}");
                    set_storage(HashMap::default());
                    let mut history = History::new(seed);
                    (0..STEPS).for_each(|step| history.step(step));
                    history.complete();
                }
            });
        }
    });
}

//! Random histories of a source chain with reorgs. After every step the recipients
//! must not have more payouts than the final chain has deposits, and in the end
//! exactly as many, with one `FinTransferEvent` for each nonce.
//!
//! The reorgs only reorder the deposits. A deposit that a reorg drops or changes
//! is a real loss, which only the USD limit bounds. No fast proof of an old fork
//! arrives after the first secure proof: see `FastProverConfig::account_id`.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use near_sdk::test_utils::{get_logs, VMContextBuilder};
use near_sdk::{
    borsh, env, mock, serde_json, test_vm_config, MockedBlockchain, NearToken, PromiseOrValue,
    RuntimeFeesConfig,
};
use omni_types::prover_result::InitTransferMessage;

use super::fast_prover_test::{
    cached, contract, fin_fast_message, hash, id, in_flight, message, message_with_msg, paid_out,
    resolve_fast_call, resolve_secure_call, secure, set_env, DAO,
};
use crate::Contract;

const HISTORIES: u64 = 300;
const THREADS: usize = 4;
const STEPS: usize = 90;
const DEPOSITS: usize = 6;
const KINDS: usize = 4;

/// Two kinds go through `ft_transfer`, two through `ft_transfer_call`.
fn deposit(kind: usize, nonce: usize) -> InitTransferMessage {
    let nonce = nonce as u64;
    match kind {
        0 => message(nonce, 10),
        1 => message(nonce, 11),
        2 => message_with_msg(nonce, 12),
        _ => message_with_msg(nonce, 13),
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
    env::set_blockchain_interface(MockedBlockchain::new(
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
struct Call {
    fast: bool,
    kind: usize,
    transfer: InitTransferMessage,
}

impl Call {
    /// Only `ft_transfer_call` can be refused.
    fn kept(&self, random: &mut Random) -> bool {
        self.transfer.msg.is_empty() || random.below(2) == 0
    }
}

struct History {
    random: Random,
    contract: Contract,
    /// Kinds of the deposits by nonce: two forks and the final chain.
    forks: [Vec<usize>; 3],
    /// Payouts that the recipients have or, for a running call, may still keep.
    payouts: [usize; KINDS],
    running: Vec<Call>,
    /// Calls whose callback failed, and whether the recipient kept the tokens.
    failed: Vec<(Call, bool)>,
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
            payouts: [0; KINDS],
            running: vec![],
            failed: vec![],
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

    fn paid(&mut self, fast: bool, kind: usize, transfer: InitTransferMessage) {
        self.payouts[kind] += 1;
        self.running.push(Call {
            fast,
            kind,
            transfer,
        });
    }

    fn fast(&mut self, fork: usize, nonce: usize) {
        let kind = self.forks[fork][nonce];
        let transfer = deposit(kind, nonce);
        let prover = ["fast", "safe"][self.random.below(2)];
        let result = self.receipt(|contract| fin_fast_message(contract, prover, transfer.clone()));
        if result.is_some() {
            self.paid(true, kind, transfer);
        }
    }

    fn secure(&mut self, nonce: usize) {
        self.secure_started = true;
        let kind = self.forks[2][nonce];
        let transfer = deposit(kind, nonce);
        let result = self.receipt(|contract| secure(contract, transfer.clone()));
        // `Value` means that a fast payout was settled.
        if let Some(PromiseOrValue::Promise(_)) = result {
            self.paid(false, kind, transfer);
        }
    }

    fn finish(&mut self, call: &Call, kept: bool) {
        let used = if kept { call.transfer.amount.0 } else { 0 };
        self.receipt(|contract| {
            if call.fast {
                resolve_fast_call(contract, &call.transfer, used);
            } else {
                resolve_secure_call(contract, &call.transfer, used);
            }
        })
        .unwrap();
        self.payouts[call.kind] -= usize::from(!kept);
    }

    fn resolve_as_dao(&mut self, call: &Call, kept: bool) {
        self.receipt(|contract| {
            set_env(DAO, NearToken::from_yoctonear(0), vec![]);
            contract.resolve_fast_transfer(call.transfer.clone(), kept);
        })
        .unwrap();
    }

    fn step(&mut self, step: usize) {
        let fork = (step * 6 / STEPS).min(2);
        let nonce = self.random.below(DEPOSITS);
        match self.random.below(12) {
            0..=3 => {
                // A proof from before the last reorg may still be on its way.
                let late = !self.secure_started && self.random.below(3) == 0;
                self.fast(if late { fork.saturating_sub(1) } else { fork }, nonce);
            }
            4..=6 if fork == 2 => self.secure(nonce),
            7 | 8 => {
                if let Some(call) = self.random.take(&mut self.running) {
                    let kept = call.kept(&mut self.random);
                    self.finish(&call, kept);
                }
            }
            9 => {
                if let Some(call) = self.random.take(&mut self.running) {
                    if call.fast {
                        let kept = call.kept(&mut self.random);
                        self.payouts[call.kind] -= usize::from(!kept);
                        // A plain transfer is recorded as paid from the start.
                        if !call.transfer.msg.is_empty() {
                            self.failed.push((call, kept));
                        }
                    } else {
                        self.running.push(call);
                    }
                }
            }
            10 => {
                if let Some((call, kept)) = self.random.take(&mut self.failed) {
                    self.resolve_as_dao(&call, kept);
                }
            }
            11 => {
                let hash = hash(&deposit(self.random.below(KINDS), 0));
                let pause = self.random.below(2) == 0;
                self.receipt(|contract| {
                    set_env(DAO, NearToken::from_yoctonear(0), vec![]);
                    contract.release_fast_transfers(vec![hash]);
                    if pause {
                        contract.pause_fast_transfers(None);
                    } else {
                        contract.unpause_fast_transfers(None);
                    }
                })
                .unwrap();
            }
            _ => {}
        }
    }

    fn assert_no_double_spend(&self) {
        for kind in 0..KINDS {
            assert!(
                self.payouts[kind] <= self.deposits(kind),
                "double spend of {kind}: {:?}, forks {:?}",
                self.payouts,
                self.forks
            );
        }
    }

    /// Every callback and secure proof arrives. The first round settles all fast
    /// payouts, the second one pays the ids that conflicted with them, and the third
    /// one repeats every proof.
    fn complete(&mut self) {
        while let Some((call, kept)) = self.failed.pop() {
            self.resolve_as_dao(&call, kept);
        }
        for _ in 0..3 {
            while let Some(call) = self.running.pop() {
                self.finish(&call, true);
            }
            for nonce in 0..DEPOSITS {
                self.secure(nonce);
                self.assert_no_double_spend();
            }
        }
        while let Some(call) = self.running.pop() {
            self.finish(&call, true);
        }
    }

    fn assert_complete(&self) {
        let mut amount = 0;
        for kind in 0..KINDS {
            assert_eq!(self.payouts[kind], self.deposits(kind), "kind {kind}");
            amount += self.deposits(kind) as u128 * deposit(kind, 0).amount.0;
        }
        assert_eq!(paid_out(&self.contract), amount);
        assert_eq!(self.final_events, [1; DEPOSITS]);
        assert!((0..DEPOSITS as u64).all(|nonce| self.contract.is_transfer_finalised(id(nonce))));
        assert_eq!(self.contract.get_unconfirmed_transfers_count(), 0);
        assert_eq!(in_flight(&self.contract, "fast"), 0);
        assert_eq!(in_flight(&self.contract, "safe"), 0);
        assert!(self.contract.get_fast_transfer_hash(id(0)).is_none());
    }
}

fn check_history(seed: u64) {
    println!("history {seed}");
    set_storage(HashMap::default());
    let mut history = History::new(seed);
    for step in 0..STEPS {
        history.step(step);
        history.assert_no_double_spend();
    }
    history.complete();
    history.assert_complete();
}

#[test]
fn reordered_deposits_are_never_paid_twice() {
    std::thread::scope(|scope| {
        for first in 0..THREADS as u64 {
            scope.spawn(move || (first..HISTORIES).step_by(THREADS).for_each(check_history));
        }
    });
}

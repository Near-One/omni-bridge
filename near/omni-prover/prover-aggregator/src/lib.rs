//! Prover aggregator (skeleton).
//!
//! Registered in the bridge as the prover for a chain. Sends a proof to one of
//! `provers`, ordered from the fastest and least secure to the most secure.
//! The last prover is the secure one: its result is returned as is.
//! The others are limited by volume (TODO).

use borsh::BorshDeserialize;
use near_sdk::json_types::U128;
use near_sdk::{env, ext_contract, near, AccountId, Gas, PanicOnDefault, Promise, PromiseError};
use omni_types::prover_result::{ProverResult, ProverResultWithHeight};
use omni_types::OmniAddress;

// TODO: tune.
const VERIFY_PROOF_GAS: Gas = Gas::from_tgas(30);
const VERIFY_PROOF_CALLBACK_GAS: Gas = Gas::from_tgas(10);

/// Like `verify_proof`, but returns `ProverResultWithHeight`.
// TODO: implement `verify_proof_v2` in evm-prover and mpc-omni-prover
// (and in wormhole, returning `None`, if it is used here).
#[ext_contract(ext_prover)]
pub trait Prover {
    fn verify_proof_v2(&self, #[serializer(borsh)] input: Vec<u8>);
}

/// TODO: move to `omni_types::prover_args`.
#[near(serializers = [borsh])]
pub struct AggregatorVerifyProofArgs {
    /// One of `provers`. An account, not an index, so the list can change
    /// without changing the relayer.
    pub prover_account_id: AccountId,
    pub prover_args: Vec<u8>,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct ProverAggregator {
    /// From the fastest and least secure to the most secure.
    /// The last one is not limited by volume.
    pub provers: Vec<AccountId>,
    // TODO: bridge account id (the only allowed caller), volume limits and their state.
}

#[near]
impl ProverAggregator {
    #[init]
    #[private]
    #[must_use]
    pub fn init(provers: Vec<AccountId>) -> Self {
        // TODO: require a non-empty list.
        Self { provers }
    }

    #[allow(clippy::needless_pass_by_value)]
    pub fn verify_proof(&self, #[serializer(borsh)] input: Vec<u8>) -> Promise {
        // TODO: only the bridge may call this.
        let args = AggregatorVerifyProofArgs::try_from_slice(&input)
            .unwrap_or_else(|_| env::panic_str("ERR_PARSE_ARGS"));

        let index = self
            .provers
            .iter()
            .position(|prover| prover == &args.prover_account_id)
            .unwrap_or_else(|| env::panic_str("ERR_UNKNOWN_PROVER"));
        let is_last = index + 1 == self.provers.len();

        ext_prover::ext(args.prover_account_id)
            .with_static_gas(VERIFY_PROOF_GAS)
            .verify_proof_v2(args.prover_args)
            .then(
                Self::ext(env::current_account_id())
                    .with_static_gas(VERIFY_PROOF_CALLBACK_GAS)
                    .verify_proof_callback(is_last),
            )
    }

    #[private]
    #[handle_result]
    #[result_serializer(borsh)]
    pub fn verify_proof_callback(
        &mut self,
        #[serializer(borsh)] is_last: bool,
        #[callback_result]
        #[serializer(borsh)]
        call_result: Result<ProverResultWithHeight, PromiseError>,
    ) -> Result<ProverResult, String> {
        let ProverResultWithHeight {
            result,
            block_height: _block_height,
        } = call_result.map_err(|_| "ERR_INNER_PROVER_FAILED".to_owned())?;

        if !is_last {
            // TODO: volumetric check with `block_height`, then record the volume.
            return Err("ERR_VOLUME_CHECK_NOT_IMPLEMENTED".to_owned());
        }

        // The bridge gets the plain `ProverResult`, as from any other prover.
        Ok(result)
    }

    /// Tells the relayer which prover to use for a transfer: the fastest one
    /// whose volume limits it fits right now, or the last one if none.
    /// Only a hint: the real check is in `verify_proof_callback`.
    #[allow(unused_variables, clippy::needless_pass_by_value)]
    pub fn get_prover(&self, token: OmniAddress, amount: U128, block_height: u64) -> AccountId {
        // TODO: pick the fastest prover that fits the volume limits, using the
        // finalized height stored in the volumetric state.
        self.provers
            .last()
            .unwrap_or_else(|| env::panic_str("ERR_NO_PROVERS"))
            .clone()
    }
}

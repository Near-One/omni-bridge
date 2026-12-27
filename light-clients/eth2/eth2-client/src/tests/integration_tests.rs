#[cfg(test)]
mod integration_tests {
    use crate::tests::utils::get_sepolia_test_data;
    use crate::tests::utils::InitOptions;
    use borsh::{BorshDeserialize, BorshSerialize};
    use eth2_utility::consensus::Network;
    use eth2_utility::types::InitInput;
    use eth_types::eth2::{ExtendedBeaconBlockHeader, SyncCommittee};
    use eth_types::{Address, Bloom, H256, H64, U256};
    use std::sync::Arc;

    use near_api::{
        types::transaction::actions::{Action, FunctionCallAction},
        Contract, NetworkConfig, Signer, Transaction,
    };
    use near_sandbox::{
        config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY, GenesisAccount, Sandbox, SandboxConfig,
    };
    use near_sdk::{AccountId, Gas, NearToken};
    use serde::{Deserialize, Serialize};

    const WASM_FILEPATH: &str = "../target/near/eth2_client/eth2_client.wasm";

    #[derive(Debug, Clone, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
    struct BlockHeaderV1 {
        pub parent_hash: H256,
        pub uncles_hash: H256,
        pub author: Address,
        pub state_root: H256,
        pub transactions_root: H256,
        pub receipts_root: H256,
        pub log_bloom: Bloom,
        pub difficulty: U256,
        #[serde(with = "serde_utils::u64_hex_be")]
        pub number: u64,
        pub gas_limit: U256,
        pub gas_used: U256,
        #[serde(with = "serde_utils::u64_hex_be")]
        pub timestamp: u64,
        #[serde(with = "serde_utils::hex_vec")]
        pub extra_data: Vec<u8>,
        pub mix_hash: H256,
        pub nonce: H64,
        #[serde(with = "eth_types::u64_hex_be_option")]
        pub base_fee_per_gas: Option<u64>,
        pub withdrawals_root: Option<H256>,

        pub hash: Option<H256>,
        pub partial_hash: Option<H256>,
    }

    impl From<eth_types::BlockHeader> for BlockHeaderV1 {
        fn from(item: eth_types::BlockHeader) -> Self {
            serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap()
        }
    }

    #[derive(Clone, BorshDeserialize, BorshSerialize)]
    struct InitInputV1 {
        pub network: Network,
        pub finalized_execution_header: BlockHeaderV1,
        pub finalized_beacon_header: ExtendedBeaconBlockHeader,
        pub current_sync_committee: SyncCommittee,
        pub next_sync_committee: SyncCommittee,
        pub validate_updates: bool,
        pub verify_bls_signatures: bool,
        pub hashes_gc_threshold: u64,
        pub max_submitted_blocks_by_account: u32,
        pub trusted_signer: Option<near_sdk::AccountId>,
    }

    impl From<InitInput> for InitInputV1 {
        fn from(message: InitInput) -> Self {
            Self {
                network: message.network,
                finalized_execution_header: message.finalized_execution_header.into(),
                finalized_beacon_header: message.finalized_beacon_header,
                current_sync_committee: message.current_sync_committee,
                next_sync_committee: message.next_sync_committee,
                validate_updates: message.validate_updates,
                verify_bls_signatures: message.verify_bls_signatures,
                hashes_gc_threshold: message.hashes_gc_threshold,
                max_submitted_blocks_by_account: 10000,
                trusted_signer: message.trusted_signer,
            }
        }
    }

    struct TestEnv {
        // The node stops when this is dropped.
        _sandbox: Sandbox,
        network: NetworkConfig,
        // All sandbox accounts have the same key, so they share one signer.
        signer: Arc<Signer>,
        contract: Contract,
        alice: AccountId,
    }

    async fn initialize_client<U: BorshSerialize>(
        init_input: U,
        file_path: &str,
    ) -> anyhow::Result<TestEnv> {
        let mut config = SandboxConfig::default();
        for (id, balance) in [("eth2-client", 100), ("alice", 30)] {
            config.additional_accounts.push(GenesisAccount {
                balance: NearToken::from_near(balance),
                ..GenesisAccount::default_with_name(id.parse()?)
            });
        }
        let sandbox = Sandbox::start_sandbox_with_config(config).await?;
        let network = NetworkConfig::from_rpc_url("sandbox", sandbox.rpc_addr.parse()?);
        let signer = Signer::from_secret_key(DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.parse()?)?;

        let contract = Contract("eth2-client".parse()?);
        let alice: AccountId = "alice".parse()?;

        Contract::deploy(contract.account_id().clone())
            .use_code(std::fs::read(file_path)?)
            .without_init_call()
            .with_signer(signer.clone())
            .send_to(&network)
            .await?
            .into_result()?;
        contract
            .call_function_borsh("init", init_input)
            .transaction()
            .with_signer(contract.account_id().clone(), signer.clone())
            .send_to(&network)
            .await?
            .into_result()?;

        // Grant alice the bypass roles so she passes the trusted_relayer guard
        // on submit methods. The contract is super admin (set during init), so
        // it can grant roles.
        for role in [
            "UnrestrictedSubmitLightClientUpdate",
            "UnrestrictedSubmitExecutionHeader",
        ] {
            contract
                .call_function(
                    "acl_grant_role",
                    serde_json::json!({ "role": role, "account_id": alice }),
                )
                .transaction()
                .with_signer(contract.account_id().clone(), signer.clone())
                .send_to(&network)
                .await?
                .into_result()?;
        }

        Ok(TestEnv {
            _sandbox: sandbox,
            network,
            signer,
            contract,
            alice,
        })
    }

    #[tokio::test]
    async fn sepolia_submit_and_verify_update() -> anyhow::Result<()> {
        // Load Sepolia data
        let (headers, updates, init_input) = get_sepolia_test_data(Some(InitOptions {
            validate_updates: false,
            verify_bls_signatures: false,
            hashes_gc_threshold: 51_000,
            trusted_signer: None,
        }));

        let env = initialize_client(init_input, WASM_FILEPATH).await?;
        // pick first 32 blocks from our window
        let slice = &headers[0][1..33];
        let last = slice.last().unwrap().calculate_hash();

        let mut update = updates[1].clone();
        update.finalized_header.execution_block_hash = last;

        // Submit the light‐client update
        env.contract
            .call_function_borsh("submit_beacon_chain_light_client_update", update)
            .transaction()
            .gas(Gas::from_tgas(300))
            .with_signer(env.alice.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        // Submit execution headers in reverse order
        for chunk in slice.iter().rev().collect::<Vec<_>>().chunks(50) {
            let mut actions = vec![];
            for h in chunk {
                actions.push(Action::FunctionCall(Box::new(FunctionCallAction {
                    method_name: "submit_execution_header".to_string(),
                    args: borsh::to_vec(h)?,
                    gas: Gas::from_tgas(6),
                    deposit: NearToken::from_yoctonear(0),
                })));
            }
            Transaction::construct(env.alice.clone(), env.contract.account_id().clone())
                .add_actions(actions)
                .with_signer(env.signer.clone())
                .send_to(&env.network)
                .await?
                .assert_success();
        }

        // Verify that each block’s hash is stored
        for h in slice {
            let result: Option<H256> = env
                .contract
                .call_function_borsh("block_hash_safe", h.number)
                .read_only_borsh()
                .fetch_from(&env.network)
                .await?
                .data;
            assert!(result.is_some(), "block {} missing", h.number);
        }

        Ok(())
    }
}

#[cfg(feature = "bitcoin")]
mod common;

#[cfg(feature = "bitcoin")]
mod test_basics {
    use crate::common::TestEnv;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use btc_types::contract_args::{
        InitArgs, ProofArgs, ProofArgsV2, TxInclusionInfo, TxInclusionProof,
    };
    use btc_types::hash::H256;
    use btc_types::header::{ExtendedHeader, Header};
    use near_api::{types::Account, Contract, NearGas};
    use near_sandbox::config::DEFAULT_GENESIS_ACCOUNT;
    use near_sdk::AccountId;
    use near_sdk::NearToken;
    use serde_json::json;
    use std::fs::File;
    use std::io::BufReader;

    const STORAGE_DEPOSIT_PER_BLOCK: NearToken = NearToken::from_millinear(500);

    async fn view_contract(env: &TestEnv) -> Result<Account, Box<dyn std::error::Error>> {
        let account = near_api::Account(env.contract.account_id().clone())
            .view()
            .fetch_from(&env.network)
            .await?;
        Ok(account.data)
    }

    async fn stable_balance(env: &TestEnv) -> Result<NearToken, Box<dyn std::error::Error>> {
        env.sandbox.fast_forward(1).await?;
        let account = near_api::Account(env.user_account.clone())
            .view()
            .fetch_from(&env.network)
            .await?;
        Ok(account.data.amount)
    }

    fn build_contract() -> Vec<u8> {
        let artifact = cargo_near_build::build_with_cli(cargo_near_build::BuildOpts {
            manifest_path: Some("./Cargo.toml".into()),
            ..Default::default()
        })
        .unwrap_or_else(|e| panic!("building contract: {e:?}"));
        std::fs::read(artifact).unwrap()
    }

    // 12-block bootstrap list: genesis + 11 fake blocks branching from genesis with
    // bits=0x207FFFFF (near-zero work). This satisfies the MEDIAN_TIME_SPAN+1
    // requirement while keeping genesis at height 0. Blocks submitted after init
    // with normal bits (e.g. 486_604_799) have enough chainwork to be promoted
    // over the fake mainchain tip.
    fn make_init_submit_blocks() -> Vec<Header> {
        let genesis = genesis_block_header();
        let genesis_hash = genesis.block_hash().to_string();
        let mut blocks = vec![genesis];
        for i in 0u32..11 {
            let fake: Header = serde_json::from_value(serde_json::json!({
                "version": 1,
                "prev_block_hash": genesis_hash,
                "merkle_root": "0000000000000000000000000000000000000000000000000000000000000000",
                "time": 1_231_006_506u32 + i,
                "bits": 0x207fffffu32,
                "nonce": i,
            }))
            .unwrap();
            blocks.push(fake);
        }
        blocks
    }

    async fn init_contract() -> Result<TestEnv, Box<dyn std::error::Error>> {
        init_contract_with_gc(20).await
    }

    /// Inits with the genesis block only and submits the fake blocks of
    /// `make_init_submit_blocks`; with `skip_pow_verification` there is no bootstrap.
    async fn init_contract_with_gc(
        gc_threshold: u64,
    ) -> Result<TestEnv, Box<dyn std::error::Error>> {
        let contract_wasm = build_contract();

        let env = TestEnv::deploy(contract_wasm).await?;

        let submit_blocks = make_init_submit_blocks();
        let args = InitArgs {
            genesis_block_hash: submit_blocks[0].block_hash(),
            genesis_block_height: 0,
            skip_pow_verification: true,
            gc_threshold,
            network: btc_types::network::Network::Mainnet,
            genesis_block: submit_blocks[0].clone(),
        };
        // Call the init method on the contract
        env.contract
            .call_function(
                "init",
                json!({
                    "args": serde_json::to_value(args).unwrap(),
                }),
            )
            .transaction()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        env.grant_relayer_role().await?;
        submit_headers(
            &env,
            &env.user_account,
            "submit_blocks",
            submit_blocks[1..].to_vec(),
        )
        .await?;

        Ok(env)
    }

    async fn submit_headers(
        env: &TestEnv,
        relayer: &AccountId,
        method: &str,
        headers: Vec<Header>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let num_headers = u128::try_from(headers.len()).unwrap();
        env.contract
            .call_function_borsh(method, headers)
            .transaction()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(num_headers))
            .max_gas()
            .with_signer(relayer.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();
        Ok(())
    }

    async fn init_contract_from_file(
        gc_threshold: u64,
    ) -> Result<(TestEnv, Vec<Vec<Header>>), Box<dyn std::error::Error>> {
        let contract_wasm = build_contract();

        let env = TestEnv::deploy(contract_wasm).await?;

        let all_block_headers =
            read_blocks_from_json("./tests/data/blocks_headers_685440-687456_mainnet.json");

        // Bootstrap 12 blocks (685440-685451) so that MTP can be computed for the
        // first submitted block (needs 11 ancestors in storage).
        // Layout in JSON: batch[0]=[685440], batch[1]=[685441-685446], batch[2][0..5]=[685447-685451]
        let mut init_blocks: Vec<Header> = Vec::new();
        init_blocks.push(all_block_headers[0][0].clone());
        init_blocks.extend_from_slice(&all_block_headers[1]);
        init_blocks.extend_from_slice(&all_block_headers[2][..5]);
        assert_eq!(init_blocks.len(), 12);

        let args = InitArgs {
            genesis_block_hash: init_blocks[0].block_hash(),
            genesis_block_height: 685_440,
            skip_pow_verification: false,
            gc_threshold,
            network: btc_types::network::Network::Mainnet,
            genesis_block: init_blocks[0].clone(),
        };
        // Call the init method on the contract
        env.contract
            .call_function(
                "init",
                json!({
                    "args": serde_json::to_value(args).unwrap(),
                }),
            )
            .transaction()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        env.grant_relayer_role().await?;
        submit_headers(
            &env,
            env.contract.account_id(),
            "bootstrap_blocks",
            init_blocks[1..].to_vec(),
        )
        .await?;

        // Return blocks NOT yet submitted (batch[2][5..] onward).
        let remaining = remaining_after_init(&all_block_headers);
        Ok((env, remaining))
    }

    // Returns the blocks from the JSON that are not included in the 12-block bootstrap.
    // The first 12 blocks are: batch[0] (1) + batch[1] (6) + batch[2][0..5] (5).
    fn remaining_after_init(all_headers: &[Vec<Header>]) -> Vec<Vec<Header>> {
        let mut result = Vec::new();
        if all_headers[2].len() > 5 {
            result.push(all_headers[2][5..].to_vec());
        }
        result.extend_from_slice(&all_headers[3..]);
        result
    }

    /// Initializes a sandbox contract from the wasm currently deployed on
    /// mainnet (`btc-client.bridge.near`, V3 state layout), upgrades it to the
    /// locally built wasm and verifies that `migrate` keeps the state intact.
    #[tokio::test]
    async fn test_migration_from_mainnet_wasm() -> Result<(), Box<dyn std::error::Error>> {
        let mainnet_code = Contract("btc-client.bridge.near".parse()?)
            .wasm()
            .fetch_from_mainnet()
            .await?
            .data;
        let old_wasm = STANDARD.decode(mainnet_code.code_base64)?;

        let env = TestEnv::deploy(old_wasm).await?;

        // The mainnet wasm still takes the pre-bootstrap `InitArgs` layout.
        let submit_blocks = make_init_submit_blocks();
        env.contract
            .call_function(
                "init",
                json!({ "args": {
                    "genesis_block_hash": submit_blocks[0].block_hash(),
                    "genesis_block_height": 0,
                    "skip_pow_verification": true,
                    "gc_threshold": 20,
                    "network": btc_types::network::Network::Mainnet,
                    "submit_blocks": submit_blocks,
                }}),
            )
            .transaction()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let header_before_upgrade = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;

        // Upgrade to the current wasm and migrate from the V3 layout.
        let new_wasm = build_contract();
        Contract::deploy(env.contract.account_id().clone())
            .use_code(new_wasm)
            .without_init_call()
            .with_signer(env.signer.clone())
            .send_to(&env.network)
            .await?
            .into_result()?;

        env.contract
            .call_function("migrate", json!({}))
            .transaction()
            .max_gas()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        // State is intact after the migration and the contract is functional.
        let last_header = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(last_header, header_before_upgrade);

        env.grant_relayer_role().await?;
        let (main_block, _, _) = make_reorg_test_blocks();
        env.contract
            .call_function_borsh("submit_blocks", vec![main_block])
            .transaction()
            .max_gas()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        Ok(())
    }

    #[tokio::test]
    async fn test_setting_genesis_block() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        // genesis + 11 bootstrapped fake blocks; verify genesis is recorded at height 0
        let block_hash = env
            .contract
            .call_function("get_block_hash_by_height", json!({"height": 0}))
            .read_only::<Option<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(block_hash, Some(genesis_block_header().block_hash()));

        Ok(())
    }

    /// Build three test blocks branching from fake_0 (the init mainchain tip):
    ///   - main_block: extends fake_0 on mainchain (height 2)
    ///   - fork_1:     extends fake_0 as fork      (height 2, same chainwork as main_block)
    ///   - fork_2:     extends fork_1               (height 3, higher chainwork → triggers reorg)
    fn make_reorg_test_blocks() -> (Header, Header, Header) {
        let init_blocks = make_init_submit_blocks();
        let fake_0_hash = init_blocks[1].block_hash().to_string();

        let main_block: Header = serde_json::from_value(json!({
            "version": 1,
            "prev_block_hash": fake_0_hash,
            "merkle_root": "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "time": 1_231_006_510,
            "bits": 486_604_799,
            "nonce": 2_083_236_893_u32,
        }))
        .unwrap();

        let fork_1: Header = serde_json::from_value(json!({
            "version": 1,
            "prev_block_hash": fake_0_hash,
            "merkle_root": "0e3e2357e806b6cdb1f70b54c3a3a17b6714ee1f0e68bebb44a74b1efd512098",
            "time": 1_231_469_665,
            "nonce": 2_573_394_689_u32,
            "bits": 486_604_799,
        }))
        .unwrap();

        let fork_1_hash = fork_1.block_hash().to_string();
        let fork_2: Header = serde_json::from_value(json!({
            "version": 1,
            "prev_block_hash": fork_1_hash,
            "merkle_root": "9b0fc92260312ce44e74ef369f5c66bbb85848f2eddd5a7a1cde251e54ccfdd5",
            "time": 1_231_469_744,
            "nonce": 1_639_830_024_u32,
            "bits": 486_604_799,
        }))
        .unwrap();

        (main_block, fork_1, fork_2)
    }

    #[tokio::test]
    async fn test_setting_chain_reorg() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (main_block, fork_1, fork_2) = make_reorg_test_blocks();

        let storage_usage_init = view_contract(&env).await?.storage_usage;

        // main_block extends fake_0 (current tip) → goes to mainchain at height 2
        env.contract
            .call_function_borsh("submit_blocks", [main_block].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let storage_usage_one_block = view_contract(&env).await?.storage_usage;

        // fork_1 also extends fake_0 but as a fork (same chainwork → not promoted)
        env.contract
            .call_function_borsh("submit_blocks", [fork_1].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let storage_usage_fork = view_contract(&env).await?.storage_usage;

        // fork_2 extends fork_1 (higher chainwork → reorg, becomes new tip)
        env.contract
            .call_function_borsh("submit_blocks", [fork_2.clone()].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let storage_usage_after = view_contract(&env).await?.storage_usage;
        // Reorg removes main_block from storage (replaced by fork_1 at height 2).
        // delta_reorg = mainchain map overhead only (pool nets to zero: +fork_2, −main_block).
        // delta_one  = pool entry + mainchain map overhead.
        // delta_fork = pool entry only.
        // Therefore: delta_reorg == delta_one − delta_fork.
        assert_eq!(
            storage_usage_after - storage_usage_fork,
            storage_usage_one_block
                - storage_usage_init
                - (storage_usage_fork - storage_usage_one_block)
        );

        let last_header = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(last_header.block_header, fork_2.into_light());

        Ok(())
    }

    #[tokio::test]
    async fn test_view_call_verify_transaction_inclusion() -> Result<(), Box<dyn std::error::Error>>
    {
        let env = init_contract().await?;

        let result: bool = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion",
                ProofArgs {
                    tx_id: merkle_tools::H256::default(),
                    tx_block_blockhash: genesis_block_header().block_hash(),
                    tx_index: 0,
                    merkle_proof: vec![merkle_tools::H256::default()],
                    confirmations: 0,
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        assert!(!result);

        Ok(())
    }

    fn read_blocks_from_json(path: &str) -> Vec<Vec<Header>> {
        let file = File::open(path).expect("Unable to open file");
        let reader = BufReader::new(file);
        serde_json::from_reader(reader).unwrap()
    }

    #[tokio::test]
    async fn test_submit_blocks_for_period() -> Result<(), Box<dyn std::error::Error>> {
        let (env, block_headers) = init_contract_from_file(2017).await?;

        for block_headers_batch in &block_headers[..] {
            env.contract
                .call_function_borsh("submit_blocks", block_headers_batch.clone())
                .transaction()
                .deposit(STORAGE_DEPOSIT_PER_BLOCK)
                .max_gas()
                .with_signer(env.user_account.clone(), env.signer.clone())
                .send_to(&env.network)
                .await?
                .assert_success();
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_get_last_n_blocks() -> Result<(), Box<dyn std::error::Error>> {
        let (env, block_headers) = init_contract_from_file(2017).await?;

        // Submit remaining[0] (85 blocks). Together with the 12 in init = 97 total.
        env.contract
            .call_function_borsh("submit_blocks", block_headers[0].clone())
            .transaction()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let last_blocks = env
            .contract
            .call_function("get_last_n_blocks_hashes", json!({"skip": 0, "limit": 0}))
            .read_only::<Vec<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(last_blocks, vec![]);

        let last_blocks = env
            .contract
            .call_function("get_last_n_blocks_hashes", json!({"skip": 0, "limit": 200}))
            .read_only::<Vec<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(last_blocks.len(), 97);

        let last_blocks = env
            .contract
            .call_function(
                "get_last_n_blocks_hashes",
                json!({"skip": 200, "limit": 200}),
            )
            .read_only::<Vec<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(last_blocks, vec![]);

        let last_blocks = env
            .contract
            .call_function("get_last_n_blocks_hashes", json!({"skip": 10, "limit": 10}))
            .read_only::<Vec<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(
            last_blocks[0].to_string(),
            "0000000000000000000aab4a401ac27b945057be99db4ccc9631da4bb0b9d746"
        );

        assert_eq!(
            last_blocks[9].to_string(),
            "0000000000000000000758a734884015e791dee8aced3dcce049753dc5aeeacb"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_gc() -> Result<(), Box<dyn std::error::Error>> {
        let (env, block_headers) = init_contract_from_file(10).await?;

        // 12 blocks already loaded in init; submit remaining[0] (85 blocks) = 97 total.
        env.contract
            .call_function_borsh("submit_blocks", block_headers[0].clone())
            .transaction()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();
        assert_eq!(12 + block_headers[0].len(), 97);

        let mainchain_size = env
            .contract
            .call_function("get_mainchain_size", json!({}))
            .read_only::<u64>()
            .fetch_from(&env.network)
            .await?
            .data;

        // After submitting 85 blocks in one call, GC removes 85 (= batch_size), leaving 12.
        // The explicit run_mainchain_gc(100) below will then bring it down to 10.
        assert_eq!(mainchain_size, 12);

        let mainchain_blocks = env
            .contract
            .call_function("get_last_n_blocks_hashes", json!({"skip": 0, "limit": 100}))
            .read_only::<Vec<H256>>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(mainchain_blocks.len(), 12);
        for i in 0..mainchain_blocks.len() {
            assert_eq!(
                mainchain_blocks[mainchain_blocks.len() - i - 1],
                block_headers[0][block_headers[0].len() - i - 1].block_hash()
            );
        }

        env.contract
            .call_function("run_mainchain_gc", json!({"batch_size": 100}))
            .transaction()
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let mainchain_size = env
            .contract
            .call_function("get_mainchain_size", json!({}))
            .read_only::<u64>()
            .fetch_from(&env.network)
            .await?
            .data;

        assert_eq!(mainchain_size, 10);
        Ok(())
    }

    #[tokio::test]
    async fn test_payment_on_block_submission() -> Result<(), Box<dyn std::error::Error>> {
        // gc_threshold=200: init (12 blocks) is well below threshold, so the first few
        // batches require deposit. After 3 batches with deposit (~12+85+85+85=267 total),
        // GC kicks in and subsequent batches can be submitted for free.
        let (env, block_headers) = init_contract_from_file(200).await?;

        let outcome = env
            .contract
            .call_function_borsh("submit_blocks", block_headers[0].clone())
            .transaction()
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?;

        assert!(outcome
            .assert_failure()
            .to_string()
            .contains("Required deposit"));

        for block_headers_batch in block_headers.iter().take(3) {
            env.contract
                .call_function_borsh("submit_blocks", block_headers_batch.clone())
                .transaction()
                .deposit(STORAGE_DEPOSIT_PER_BLOCK)
                .max_gas()
                .with_signer(env.user_account.clone(), env.signer.clone())
                .send_to(&env.network)
                .await?
                .assert_success();
        }

        let amount_init = stable_balance(&env).await?;
        env.contract
            .call_function_borsh("submit_blocks", block_headers[3].clone())
            .transaction()
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let amount_before = stable_balance(&env).await?;
        env.contract
            .call_function_borsh("submit_blocks", block_headers[4].clone())
            .transaction()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let amount_after = stable_balance(&env).await?;
        let cost_with_deposit = amount_before
            .as_yoctonear()
            .saturating_sub(amount_after.as_yoctonear());
        let cost_without_deposit = amount_init
            .as_yoctonear()
            .saturating_sub(amount_before.as_yoctonear());
        assert!(
            cost_with_deposit < 2 * cost_without_deposit,
            "cost_with_deposit={cost_with_deposit}, cost_without_deposit={cost_without_deposit}",
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_submit_blocks_for_period_incorrect_target(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (env, mut block_headers) = init_contract_from_file(2017).await?;

        for i in 0..block_headers.len() {
            for j in 0..block_headers[i].len() {
                block_headers[i][j].bits = block_headers[0][0].bits;
            }
        }

        for i in 0..block_headers.len() {
            let outcome = env
                .contract
                .call_function_borsh("submit_blocks", block_headers[i].clone())
                .transaction()
                .deposit(STORAGE_DEPOSIT_PER_BLOCK)
                .max_gas()
                .with_signer(env.user_account.clone(), env.signer.clone())
                .send_to(&env.network)
                .await?;

            if i == block_headers.len() - 1 {
                assert!(outcome
                    .assert_failure()
                    .to_string()
                    .contains("bad-diffbits: incorrect proof of work"));
            } else {
                outcome.assert_success();
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_getting_an_error_if_submitting_unattached_block(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        let failure_message = env
            .contract
            .call_function_borsh("submit_blocks", [fork_block_header_example_2()].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_failure()
            .to_string();

        assert!(
            failure_message.contains("PrevBlockNotFound"),
            "Expected failure message to contain 'PrevBlockNotFound', but got: {failure_message}",
        );

        Ok(())
    }

    /// A random account without any roles must be rejected by the
    /// `#[trusted_relayer]` guard when calling `submit_blocks`.
    #[tokio::test]
    async fn test_unauthorized_account_cannot_submit_blocks(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        // The default sandbox account has no role.
        let unauthorized_account: AccountId = DEFAULT_GENESIS_ACCOUNT.as_str().parse()?;

        let init_blocks = make_init_submit_blocks();
        let fake_0_hash = init_blocks[1].block_hash().to_string();
        let block: Header = serde_json::from_value(json!({
            "version": 1,
            "prev_block_hash": fake_0_hash,
            "merkle_root": "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "time": 1_231_006_510,
            "bits": 486_604_799,
            "nonce": 2_083_236_893_u32,
        }))
        .unwrap();

        let failure_message = env
            .contract
            .call_function_borsh("submit_blocks", [block].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(unauthorized_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_failure()
            .to_string();
        assert!(
            failure_message.contains("Relayer is not active"),
            "Expected failure message to contain 'Relayer is not active', but got: {failure_message}",
        );

        Ok(())
    }

    fn genesis_block_header() -> Header {
        let json_value = serde_json::json!({
            "version": 1,
            "prev_block_hash": "0000000000000000000000000000000000000000000000000000000000000000",
            "merkle_root": "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b",
            "time": 1_231_006_505,
            "bits": 486_604_799,
            "nonce": 2_083_236_893
        });

        serde_json::from_value(json_value).expect("value is invalid")
    }

    fn fork_block_header_example_2() -> Header {
        let json_value = serde_json::json!({
            // "hash": "000000006a625f06636b8bb6ac7b960a8d03705d1ace08b1a19da3fdcc99ddbd",
            // "chainwork": "0000000000000000000000000000000000000000000000000000000300030003",
        "version": 1,
        "merkle_root": "9b0fc92260312ce44e74ef369f5c66bbb85848f2eddd5a7a1cde251e54ccfdd5",
        "time": 1_231_469_744,
        "nonce": 1_639_830_024,
        "bits": 486_604_799,
        "prev_block_hash": "00000000839a8e6886ab5951d76f411475428afc90947ee320161bbf18eb6048",
        });

        serde_json::from_value(json_value).expect("value is invalid")
    }

    /// Helper: creates a custom block with a 2-tx merkle tree and submits it to the contract.
    /// Returns (block_header, coinbase_hash, tx_hash).
    ///
    /// Tree structure:
    ///   merkle_root = double_sha256(coinbase_hash || tx_hash)
    ///   coinbase at index 0, tx at index 1
    async fn submit_two_tx_block(
        env: &TestEnv,
    ) -> Result<(Header, H256, H256), Box<dyn std::error::Error>> {
        // Builds directly on genesis -> tx block lands at height 1.
        let genesis: H256 = "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
            .parse()
            .unwrap();
        submit_two_tx_block_on(env, genesis, 1_231_006_506, 2_083_236_893).await
    }

    /// Same 2-tx merkle tree as `submit_two_tx_block`, but built on top of an
    /// arbitrary parent block hash (so the tx block can sit at any height).
    /// Returns (block_header, coinbase_hash, tx_hash).
    async fn submit_two_tx_block_on(
        env: &TestEnv,
        prev_block_hash: H256,
        time: u32,
        nonce: u32,
    ) -> Result<(Header, H256, H256), Box<dyn std::error::Error>> {
        let coinbase_hash: H256 =
            "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b"
                .parse()
                .unwrap();
        let tx_hash: H256 = "0e3e2357e806b6cdb1f70b54c3a3a17b6714ee1f0e68bebb44a74b1efd512098"
            .parse()
            .unwrap();

        let mut concat = Vec::with_capacity(64);
        concat.extend(coinbase_hash.0);
        concat.extend(tx_hash.0);
        let merkle_root: H256 = btc_types::hash::double_sha256(&concat);

        let block = Header {
            version: 1,
            prev_block_hash,
            merkle_root,
            time,
            bits: 486_604_799,
            nonce,
        };

        env.contract
            .call_function_borsh("submit_blocks", [block.clone()].to_vec())
            .transaction()
            .gas(NearGas::from_tgas(10))
            .deposit(STORAGE_DEPOSIT_PER_BLOCK)
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        Ok((block, coinbase_hash, tx_hash))
    }

    /// Submits `count` empty blocks chained on top of `parent`, advancing the
    /// mainchain tip. `init_contract` sets `skip_pow_verification = true`, so any
    /// prev-linked header extends the chain. Returns the new tip header.
    async fn extend_chain(
        env: &TestEnv,
        parent: &Header,
        count: u32,
    ) -> Result<Header, Box<dyn std::error::Error>> {
        let mut prev = parent.clone();
        for i in 0..count {
            let next = Header {
                version: 1,
                prev_block_hash: prev.block_hash(),
                merkle_root: H256::default(),
                time: 1_231_006_600 + i,
                bits: 486_604_799,
                nonce: 1_000 + i,
            };
            env.contract
                .call_function_borsh("submit_blocks", [next.clone()].to_vec())
                .transaction()
                .gas(NearGas::from_tgas(10))
                .deposit(STORAGE_DEPOSIT_PER_BLOCK)
                .with_signer(env.user_account.clone(), env.signer.clone())
                .send_to(&env.network)
                .await?
                .assert_success();
            prev = next;
        }
        Ok(prev)
    }

    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_valid() -> Result<(), Box<dyn std::error::Error>>
    {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // Verify tx at index 1; coinbase proof for coinbase at index 0.
        // Both proofs have depth 1: sibling is the other tx.
        let result: bool = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                    confirmations: 0,
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        assert!(result, "Valid transaction inclusion should return true");

        Ok(())
    }

    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_invalid_coinbase_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, _coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // Wrong coinbase_tx_id -> coinbase proof won't match merkle root
        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![H256::default()],
                    coinbase_tx_id: H256::default(),
                    coinbase_merkle_proof: vec![tx_hash],
                    confirmations: 0,
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when coinbase merkle proof is incorrect")
            .to_string();
        assert!(
            err.contains("Incorrect coinbase merkle proof"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_mismatched_proof_lengths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // merkle_proof has 1 element, coinbase_merkle_proof has 0 — lengths don't match
        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: tx_hash,
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![],
                    confirmations: 0,
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err(
                "Should fail when merkle proof and coinbase merkle proof have different lengths",
            )
            .to_string();
        assert!(
            err.contains("should have the same length"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_valid_coinbase_invalid_tx_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // Coinbase proof is valid, but tx proof uses wrong tx_id -> returns false
        let result: bool = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: H256::default(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                    confirmations: 0,
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        assert!(
            !result,
            "Should return false when coinbase proof is valid but transaction proof is not"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_block_not_found(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: H256::default(),
                    tx_block_blockhash: H256::default(),
                    tx_index: 0,
                    merkle_proof: vec![H256::default()],
                    coinbase_tx_id: H256::default(),
                    coinbase_merkle_proof: vec![H256::default()],
                    confirmations: 0,
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when block is not found in headers pool")
            .to_string();
        assert!(
            err.contains("block does not belong to the current main chain"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// Verifying the coinbase as if it were the target tx itself: `tx_id == coinbase_tx_id`,
    /// `tx_index == 0`, and both merkle proofs identical. This is a degenerate-but-valid
    /// case — v2 must still accept it.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_coinbase_self(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let result: bool = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: coinbase_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 0,
                    merkle_proof: vec![tx_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                    confirmations: 0,
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        assert!(
            result,
            "Verifying the coinbase itself (tx_id == coinbase_tx_id, both proofs equal) \
             should return true"
        );

        Ok(())
    }

    /// The test block is at the chain tip after `submit_two_tx_block`, so only 1
    /// confirmation is available. Asking for 2 must trigger the
    /// "Not enough blocks confirmed" require in `verify_transaction_inclusion`.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_v2_insufficient_confirmations(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_v2",
                ProofArgsV2 {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                    confirmations: 2,
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when fewer confirmations are available than requested")
            .to_string();
        assert!(
            err.contains("Not enough blocks confirmed"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    // ---------------------------------------------------------------------
    // verify_transaction_inclusion_with_heights
    //
    // Same SPV + coinbase checks as v2, but returns `Option<TxInclusionInfo>`
    // (heights) instead of a bool and does NOT enforce a confirmations threshold.
    // The block produced by `submit_two_tx_block` builds directly on genesis
    // (height 0) and becomes the chain tip, so it lands at height 1 and is also
    // the mainchain tip -> tx_block_height == mainchain_tip_height == 1.
    // ---------------------------------------------------------------------

    /// Valid coinbase + tx proof -> Some with the correct heights.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_valid(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let result: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        let info = result.expect("Valid inclusion proof should return Some(TxInclusionInfo)");
        assert_eq!(info.tx_block_height, 1, "tx block is at height 1");
        assert_eq!(
            info.mainchain_tip_height, 1,
            "the tx block is also the mainchain tip"
        );

        Ok(())
    }

    /// Coinbase proof is valid, but the tx proof reconstructs the wrong root ->
    /// returns `None` (NOT an error: a mismatching tx proof is a normal negative).
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_invalid_tx_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let result: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: H256::default(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        assert!(
            result.is_none(),
            "A non-matching transaction proof must return None"
        );

        Ok(())
    }

    /// Wrong coinbase_tx_id -> coinbase proof does not match the merkle root -> panics.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_invalid_coinbase_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, _coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![H256::default()],
                    coinbase_tx_id: H256::default(),
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when the coinbase merkle proof is incorrect")
            .to_string();
        assert!(
            err.contains("Incorrect coinbase merkle proof"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// merkle_proof and coinbase_merkle_proof have different lengths -> panics
    /// (only when the coinbase check is NOT skipped).
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_mismatched_proof_lengths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // coinbase_merkle_proof len 2 != merkle_proof len 1; coinbase_tx_id non-zero
        // so the skip branch is not taken and the length check fires.
        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash.clone(), tx_hash],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err(
                "Should fail when merkle proof and coinbase merkle proof have different lengths",
            )
            .to_string();
        assert!(
            err.contains("should have the same length"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// The coinbase proof is mandatory: the old "skip" encoding (empty coinbase
    /// proof + zero coinbase_tx_id) must be rejected — the length-equality check
    /// fires (merkle_proof len 1 vs coinbase_merkle_proof len 0).
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_empty_coinbase_proof_rejected(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash,
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash],
                    coinbase_tx_id: H256::default(),
                    coinbase_merkle_proof: vec![],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("An empty coinbase proof must be rejected: the coinbase check is mandatory")
            .to_string();
        assert!(
            err.contains("should have the same length"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// Empty coinbase proof with a non-zero coinbase_tx_id fails the same
    /// length-equality check (merkle_proof len 1 vs coinbase_merkle_proof len 0).
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_empty_coinbase_proof_nonzero_id(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash,
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("An empty coinbase proof must be rejected regardless of coinbase_tx_id")
            .to_string();
        assert!(
            err.contains("should have the same length"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// merkle_proof is empty -> the "Merkle proof is empty" require fires.
    /// Both proofs are empty so the length check passes, and coinbase_tx_id is
    /// set to the merkle root itself so the zero-length coinbase proof
    /// reconstructs the root trivially — isolating the empty-merkle-proof require.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_empty_merkle_proof(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, _coinbase_hash, _tx_hash) = submit_two_tx_block(&env).await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: H256::default(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 0,
                    merkle_proof: vec![],
                    coinbase_tx_id: block.merkle_root.clone(),
                    coinbase_merkle_proof: vec![],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when the transaction merkle proof is empty")
            .to_string();
        assert!(
            err.contains("Merkle proof is empty"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// Referenced block is absent from the mainchain index -> panics.
    /// Both proofs have length 1 so the length check passes and the mainchain
    /// lookup is what fires.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_block_not_found(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: H256::default(),
                    tx_block_blockhash: H256::default(),
                    tx_index: 0,
                    merkle_proof: vec![H256::default()],
                    coinbase_tx_id: H256::default(),
                    coinbase_merkle_proof: vec![H256::default()],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("Should fail when the referenced block is not in the mainchain")
            .to_string();
        assert!(
            err.contains("block does not belong to the current main chain"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    /// Bury the tx block under more mainchain blocks: `tx_block_height` must stay
    /// pinned to the tx block while `mainchain_tip_height` tracks the new tip.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_reports_tip_above_tx_block(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        // tx block is at height 1 and is the tip; add 5 blocks -> tip at height 6.
        let tip = extend_chain(&env, &block, 5).await?;

        let result: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        let info = result.expect("Valid inclusion proof should return Some(TxInclusionInfo)");
        assert_eq!(
            info.tx_block_height, 1,
            "tx block stays at height 1 after the chain is extended"
        );
        assert_eq!(
            info.mainchain_tip_height, 6,
            "tip height must reflect the 5 blocks added on top"
        );

        // Cross-check both heights against the contract's own height index.
        let tx_block_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": block.block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(tx_block_height, Some(info.tx_block_height));

        let tip_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": tip.block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(tip_height, Some(info.mainchain_tip_height));

        Ok(())
    }

    /// A second extension depth confirms the heights are computed from the actual
    /// chain state, not hard-coded: tx block at height 1, tip at height 11.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_tip_tracks_deeper_chain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;
        let (block, coinbase_hash, tx_hash) = submit_two_tx_block(&env).await?;

        let _tip = extend_chain(&env, &block, 10).await?;

        let result: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;

        let info = result.expect("Valid inclusion proof should return Some(TxInclusionInfo)");
        assert_eq!(info.tx_block_height, 1);
        assert_eq!(info.mainchain_tip_height, 11);

        Ok(())
    }

    /// Heights are absolute (anchored to `genesis_block_height`), so garbage
    /// collecting the *oldest* blocks must NOT shift the height of a block that
    /// survives. Scenario: build a few blocks, then the tx block, then grow the
    /// chain so GC prunes the first blocks — the tx block keeps the same height.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_stable_after_gc(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // gc_threshold = 5: at most 5 mainchain blocks are kept.
        let env = init_contract_with_gc(5).await?;

        // Blocks below the tx block: genesis(0) -> b1(1) -> b2(2) -> b3(3).
        let b3 = extend_chain(&env, &genesis_block_header(), 3).await?;

        // The tx block on top of b3 -> height 4. Chain is now exactly 5 blocks
        // (heights 0..4), so no GC has happened yet and genesis is still stored.
        let (tx_block, coinbase_hash, tx_hash) =
            submit_two_tx_block_on(&env, b3.block_hash(), 1_231_006_700, 7_000).await?;

        let proof = TxInclusionProof {
            tx_id: tx_hash.clone(),
            tx_block_blockhash: tx_block.block_hash(),
            tx_index: 1,
            merkle_proof: vec![coinbase_hash.clone()],
            coinbase_tx_id: coinbase_hash.clone(),
            coinbase_merkle_proof: vec![tx_hash.clone()],
        };

        // --- Before pruning: tx block at height 4, tip at height 4, genesis present.
        let before: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh("verify_transaction_inclusion_with_heights", proof.clone())
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        let before = before.expect("tx block should be verifiable before GC");
        assert_eq!(before.tx_block_height, 4);
        assert_eq!(before.mainchain_tip_height, 4);

        let genesis_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": genesis_block_header().block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(genesis_height, Some(0), "genesis is still stored before GC");

        // Grow the chain by 3 -> tip reaches height 7. Each submission pushes the
        // mainchain past gc_threshold=5, so the oldest blocks (genesis, b1, b2)
        // are pruned. An explicit run_mainchain_gc confirms there is nothing left
        // to trim afterwards.
        extend_chain(&env, &tx_block, 3).await?;
        env.contract
            .call_function("run_mainchain_gc", json!({ "batch_size": 100 }))
            .transaction()
            .max_gas()
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        // --- After pruning: the tx block KEPT height 4; only the tip moved to 7.
        let after: Option<TxInclusionInfo> = env
            .contract
            .call_function_borsh("verify_transaction_inclusion_with_heights", proof)
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        let after = after.expect("tx block must still be verifiable after GC");
        assert_eq!(
            after.tx_block_height, before.tx_block_height,
            "pruning the first blocks must not change the tx block height"
        );
        assert_eq!(after.tx_block_height, 4);
        assert_eq!(after.mainchain_tip_height, 7, "tip advanced to height 7");

        // The first blocks were actually removed, while the tx block survives.
        let genesis_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": genesis_block_header().block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(genesis_height, None, "genesis must be pruned by GC");

        let tx_block_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": tx_block.block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(tx_block_height, Some(4), "tx block survived GC at height 4");

        Ok(())
    }

    /// If the block holding the transaction is on a fork (stored in the headers
    /// pool but not part of the main chain) it has no main-chain height, so
    /// `lookup_tx_block_meta` panics and the call fails — even with a valid proof.
    #[tokio::test]
    async fn test_verify_transaction_inclusion_with_heights_fork_block(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = init_contract().await?;

        // Build a high-work main chain: genesis(0) -> b1(1) -> b2(2) -> b3(3).
        let _b3 = extend_chain(&env, &genesis_block_header(), 3).await?;

        // Submit the 2-tx block as a single block on genesis. Its accumulated work
        // is below the main-chain tip, so it is stored as a FORK (not promoted) and
        // gets no main-chain height.
        let (fork_block, coinbase_hash, tx_hash) = submit_two_tx_block_on(
            &env,
            genesis_block_header().block_hash(),
            1_231_006_700,
            7_000,
        )
        .await?;

        // Sanity: the fork block is not indexed on the main chain.
        let fork_height: Option<u64> = env
            .contract
            .call_function(
                "get_height_by_block_hash",
                json!({ "blockhash": fork_block.block_hash() }),
            )
            .read_only()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(
            fork_height, None,
            "the tx block must be on a fork, not the main chain"
        );

        // Even with a valid coinbase + tx proof, verification fails: the block is
        // not part of the current main chain.
        let err = env
            .contract
            .call_function_borsh(
                "verify_transaction_inclusion_with_heights",
                TxInclusionProof {
                    tx_id: tx_hash.clone(),
                    tx_block_blockhash: fork_block.block_hash(),
                    tx_index: 1,
                    merkle_proof: vec![coinbase_hash.clone()],
                    coinbase_tx_id: coinbase_hash,
                    coinbase_merkle_proof: vec![tx_hash],
                },
            )
            .read_only_raw()
            .fetch_from(&env.network)
            .await
            .expect_err("A tx whose block is on a fork must not be found on the main chain")
            .to_string();
        assert!(
            err.contains("block does not belong to the current main chain"),
            "unexpected error: {err}"
        );

        Ok(())
    }
}

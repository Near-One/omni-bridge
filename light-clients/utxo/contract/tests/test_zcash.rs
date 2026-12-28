#[cfg(feature = "zcash")]
mod common;

#[cfg(feature = "zcash")]
mod test_zcash {
    use crate::common::TestEnv;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use btc_types::contract_args::InitArgs;
    use btc_types::header::{ExtendedHeader, Header};
    use near_api::{types::transaction::result::TransactionResult, Contract};
    use near_sdk::AccountId;
    use near_sdk::NearToken;
    use serde_json::json;
    use std::fs::File;
    use std::io::BufReader;
    use std::str::FromStr;

    const STORAGE_DEPOSIT_PER_BLOCK: NearToken = NearToken::from_millinear(500);

    async fn build_contract() -> Vec<u8> {
        let artifact = cargo_near_build::build_with_cli(cargo_near_build::BuildOpts {
            manifest_path: Some(
                cargo_near_build::camino::Utf8PathBuf::from_str("./Cargo.toml")
                    .expect("camino PathBuf from str"),
            ),
            no_default_features: true,
            features: Some("zcash".to_string()),
            ..Default::default()
        })
        .unwrap_or_else(|e| panic!("building contract: {:?}", e));

        let file = artifact.canonicalize().unwrap();
        std::fs::read(&file).unwrap()
    }

    async fn init_zcash_contract() -> Result<TestEnv, Box<dyn std::error::Error>> {
        let env = init_zcash_genesis().await?;

        // 11 blocks for MTP + 17 for the pre-NU7 averaging window
        bootstrap(
            &env,
            env.contract.account_id(),
            read_zcash_blocks()[1..29].to_vec(),
        )
        .await?
        .assert_success();

        Ok(env)
    }

    async fn init_zcash_genesis() -> Result<TestEnv, Box<dyn std::error::Error>> {
        let contract_wasm = build_contract().await;

        let env = TestEnv::deploy(contract_wasm).await?;

        let initial_blocks = read_zcash_blocks();
        let genesis_block = initial_blocks[0].clone();

        let args = InitArgs {
            genesis_block_hash: genesis_block.block_hash(),
            genesis_block_height: 2940821,
            skip_pow_verification: false,
            gc_threshold: 2000,
            network: btc_types::network::Network::Mainnet,
            genesis_block,
        };

        env.contract
            .call_function(
                "init",
                json!({
                    "args": serde_json::to_value(args).unwrap(),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        env.grant_relayer_role().await?;

        Ok(env)
    }

    #[tokio::test]
    async fn test_bootstrap_blocks_is_private() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_zcash_genesis().await?;

        let failure = bootstrap(&env, &env.user_account, read_zcash_blocks()[1..29].to_vec())
            .await?
            .assert_failure();
        assert!(
            failure
                .to_string()
                .contains("Method bootstrap_blocks is private"),
            "{failure}"
        );

        let failure = submit(&env, &env.user_account, read_zcash_blocks()[1..2].to_vec())
            .await?
            .assert_failure();
        assert!(
            failure.to_string().contains("ERR_BOOTSTRAP_IN_PROGRESS"),
            "{failure}"
        );

        Ok(())
    }

    async fn submit(
        env: &TestEnv,
        relayer: &AccountId,
        headers: Vec<Header>,
    ) -> Result<TransactionResult, Box<dyn std::error::Error>> {
        call_with_headers(env, relayer, "submit_blocks", headers).await
    }

    async fn bootstrap(
        env: &TestEnv,
        relayer: &AccountId,
        headers: Vec<Header>,
    ) -> Result<TransactionResult, Box<dyn std::error::Error>> {
        call_with_headers(env, relayer, "bootstrap_blocks", headers).await
    }

    async fn call_with_headers(
        env: &TestEnv,
        relayer: &AccountId,
        method: &str,
        headers: Vec<Header>,
    ) -> Result<TransactionResult, Box<dyn std::error::Error>> {
        let num_headers = u128::try_from(headers.len()).unwrap();
        Ok(env
            .contract
            .call_function_borsh(method, headers)
            .transaction()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(num_headers))
            .max_gas()
            .with_signer(relayer.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?)
    }

    fn read_zcash_blocks() -> Vec<Header> {
        let file =
            File::open("./tests/data/zcash_initial_blocks.json").expect("Unable to open file");
        let reader = BufReader::new(file);
        serde_json::from_reader(reader).expect("Unable to parse JSON")
    }

    /// Initializes a sandbox contract from the wasm currently deployed on
    /// mainnet (`zcash-client.bridge.near`)
    #[tokio::test]
    async fn test_migration_from_mainnet_wasm() -> Result<(), Box<dyn std::error::Error>> {
        let mainnet_code = Contract("zcash-client.bridge.near".parse()?)
            .wasm()
            .fetch_from_mainnet()
            .await?
            .data;
        let old_wasm = STANDARD.decode(mainnet_code.code_base64)?;

        let env = TestEnv::deploy(old_wasm).await?;

        // The mainnet wasm (0.6.1) takes `genesis_block` in `InitArgs` and bootstraps separately.
        let initial_blocks = read_zcash_blocks();
        env.contract
            .call_function(
                "init",
                json!({ "args": {
                    "genesis_block_hash": initial_blocks[0].block_hash(),
                    "genesis_block_height": 2940821,
                    "skip_pow_verification": false,
                    "gc_threshold": 2000,
                    "network": btc_types::network::Network::Mainnet,
                    "genesis_block": initial_blocks[0],
                }}),
            )
            .transaction()
            .max_gas()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        bootstrap(
            &env,
            env.contract.account_id(),
            initial_blocks[1..29].to_vec(),
        )
        .await?
        .assert_success();

        // Upgrade to the current wasm.
        let new_wasm = build_contract().await;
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
        assert_eq!(last_header.block_header, initial_blocks[28].clone().into());

        env.grant_relayer_role().await?;
        env.contract
            .call_function_borsh("submit_blocks", initial_blocks[29..32].to_vec())
            .transaction()
            .max_gas()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(3))
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        Ok(())
    }

    #[tokio::test]
    async fn test_init() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_zcash_contract().await?;

        let last_header = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;

        let blocks = read_zcash_blocks();
        assert_eq!(last_header.block_header, blocks[28].clone().into());

        Ok(())
    }

    /// Inits a testnet contract with synthetic headers and bootstraps them in
    /// relayer-sized batches. Returns the bootstrapped chain plus one more header
    /// right after it, which is the first block that gets fully checked.
    async fn init_synthetic_testnet(
        genesis_block_height: u64,
        num_bootstrap_blocks: usize,
    ) -> Result<(TestEnv, Vec<Header>), Box<dyn std::error::Error>> {
        let env = TestEnv::deploy(build_contract().await).await?;

        let mut headers: Vec<Header> = vec![read_zcash_blocks()[0].clone()];
        for _ in 0..num_bootstrap_blocks {
            let prev = headers.last().unwrap();
            let mut header = prev.clone();
            header.prev_block_hash = prev.block_hash();
            header.time = prev.time + 25;
            headers.push(header);
        }

        let args = InitArgs {
            genesis_block_hash: headers[0].block_hash(),
            genesis_block_height,
            skip_pow_verification: false,
            gc_threshold: 2000,
            network: btc_types::network::Network::Testnet,
            genesis_block: headers[0].clone(),
        };
        env.contract
            .call_function(
                "init",
                json!({ "args": serde_json::to_value(args).unwrap() }),
            )
            .transaction()
            .max_gas()
            .with_signer(env.contract.account_id().clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        env.grant_relayer_role().await?;

        let mut max_batch_gas = 0;
        for batch in headers[1..num_bootstrap_blocks].chunks(15) {
            let result = bootstrap(&env, env.contract.account_id(), batch.to_vec())
                .await?
                .assert_success();
            max_batch_gas = max_batch_gas.max(result.total_gas_burnt.as_tgas());
        }
        println!("max bootstrap batch gas: {max_batch_gas} Tgas");

        let last_header = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(
            last_header.block_height,
            genesis_block_height + u64::try_from(num_bootstrap_blocks).unwrap() - 1
        );

        Ok((env, headers))
    }

    /// Submits the first fully checked block with wrong `bits`, so it fails right
    /// after reading the whole averaging window. Returns the burnt gas.
    async fn fully_checked_block_gas(
        env: &TestEnv,
        relayer: &AccountId,
        mut header: Header,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        header.bits = 0x1d00ffff;
        let failure = submit(env, relayer, vec![header]).await?.assert_failure();
        assert!(failure.to_string().contains("bad-diffbits"), "{failure}");
        Ok(failure.total_gas_burnt.as_gas())
    }

    /// Bootstraps 11 + 102 blocks right before the testnet NU7 activation in
    /// relayer-sized batches; the next block is fully checked.
    #[tokio::test]
    async fn test_bootstrap_before_nu7_activation() -> Result<(), Box<dyn std::error::Error>> {
        let config = btc_types::network::get_zcash_config(btc_types::network::Network::Testnet);
        let activation_height = config.nu7_activation_height.unwrap();
        let num_bootstrap_blocks = 1 + 11 + 102;

        let (env, headers) = init_synthetic_testnet(
            activation_height - u64::try_from(num_bootstrap_blocks).unwrap(),
            num_bootstrap_blocks,
        )
        .await?;

        // The synthetic block has the wrong `bits`, so it fails after the averaging window is read
        let failure = submit(
            &env,
            &env.user_account,
            vec![headers[num_bootstrap_blocks].clone()],
        )
        .await?
        .assert_failure()
        .to_string();
        assert!(failure.contains("bad-diffbits"), "{failure}");

        Ok(())
    }

    /// Estimates the gas of a real post-NU7 block: a real pre-NU7 block (17-block
    /// window, real Equihash) plus the cost of reading 85 more window headers.
    #[tokio::test]
    async fn test_check_pow_gas_after_nu7() -> Result<(), Box<dyn std::error::Error>> {
        let config = btc_types::network::get_zcash_config(btc_types::network::Network::Testnet);
        let activation_height = config.nu7_activation_height.unwrap();

        let (env, headers) = init_synthetic_testnet(activation_height - 200, 1 + 11 + 17).await?;
        let pre_nu7_window_gas =
            fully_checked_block_gas(&env, &env.user_account, headers[29].clone()).await?;

        let (env, headers) = init_synthetic_testnet(activation_height - 114, 1 + 11 + 102).await?;
        let post_nu7_window_gas =
            fully_checked_block_gas(&env, &env.user_account, headers[114].clone()).await?;

        let env = init_zcash_contract().await?;
        let blocks = read_zcash_blocks();
        let outcome = submit(&env, &env.user_account, blocks[29..30].to_vec()).await?;
        let real_one_block_gas = outcome.assert_success().total_gas_burnt.as_gas();
        let outcome = submit(&env, &env.user_account, blocks[30..32].to_vec()).await?;
        let real_two_blocks_gas = outcome.assert_success().total_gas_burnt.as_gas();

        let real_per_block_gas = real_two_blocks_gas - real_one_block_gas;
        let extra_window_gas = post_nu7_window_gas - pre_nu7_window_gas;
        let tgas = |gas: u64| gas as f64 / 1e12;
        println!(
            "window 17 failed block: {:.2} Tgas, window 102 failed block: {:.2} Tgas",
            tgas(pre_nu7_window_gas),
            tgas(post_nu7_window_gas)
        );
        println!(
            "real pre-NU7: 1 block {:.2} Tgas, 2 blocks {:.2} Tgas, per block {:.2} Tgas",
            tgas(real_one_block_gas),
            tgas(real_two_blocks_gas),
            tgas(real_per_block_gas)
        );
        println!(
            "estimated real post-NU7 per block: {:.2} Tgas, fixed cost: {:.2} Tgas",
            tgas(real_per_block_gas + extra_window_gas),
            tgas(real_one_block_gas - real_per_block_gas)
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_block_submission() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_zcash_contract().await?;

        let blocks = read_zcash_blocks();

        env.contract
            .call_function_borsh("submit_blocks", blocks[29..32].to_vec())
            .transaction()
            .max_gas()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(3))
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?
            .assert_success();

        let last_header = env
            .contract
            .call_function("get_last_block_header", json!({}))
            .read_only::<ExtendedHeader>()
            .fetch_from(&env.network)
            .await?
            .data;
        assert_eq!(last_header.block_header, blocks[31].clone().into());

        assert_eq!(last_header.block_height, 2940852);

        Ok(())
    }

    #[tokio::test]
    async fn test_block_submission_out_of_order() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_zcash_contract().await?;

        let blocks = read_zcash_blocks();

        let outcome = env
            .contract
            .call_function_borsh("submit_blocks", [blocks[30].clone()].to_vec())
            .transaction()
            .max_gas()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(3))
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?;

        assert!(outcome
            .assert_failure()
            .to_string()
            .contains("PrevBlockNotFound"));

        Ok(())
    }

    #[tokio::test]
    async fn test_block_submission_invalid_target() -> Result<(), Box<dyn std::error::Error>> {
        let env = init_zcash_contract().await?;

        let blocks = read_zcash_blocks();
        let mut invalid_block = blocks[29].clone();
        invalid_block.bits += 1;

        let outcome = env
            .contract
            .call_function_borsh("submit_blocks", [invalid_block].to_vec())
            .transaction()
            .max_gas()
            .deposit(STORAGE_DEPOSIT_PER_BLOCK.saturating_mul(3))
            .with_signer(env.user_account.clone(), env.signer.clone())
            .send_to(&env.network)
            .await?;

        assert!(outcome
            .assert_failure()
            .to_string()
            .contains("bad-diffbits: incorrect proof of work"));

        Ok(())
    }
}

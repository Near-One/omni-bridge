#[cfg(test)]
mod tests {
    use near_api::{AccountId, Contract, NearToken};
    use near_sdk::{
        json_types::{U128, U64},
        serde_json::{self, json},
    };
    use rstest::rstest;

    use crate::environment::Node;
    use crate::helpers::tests::{locker_wasm, mock_prover_wasm};

    struct TestEnv {
        node: Node,
        bridge_contract: Contract,
    }

    impl TestEnv {
        async fn new(locker_wasm: Vec<u8>, mock_prover_wasm: Vec<u8>) -> anyhow::Result<Self> {
            let node = Node::start().await?;

            let bridge_contract = node.deploy("bridge", &locker_wasm).await?;

            bridge_contract
                .call_function(
                    "new",
                    json!({
                        "mpc_signer": "mpc.testnet",
                        "nonce": U128(0),
                        "wnear_account_id": "wnear.testnet",
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(bridge_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            let prover = node.deploy("prover", &mock_prover_wasm).await?;
            bridge_contract
                .call_function(
                    "add_prover",
                    json!({
                        "chain": "Eth",
                        "account_id": prover.account_id(),
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(bridge_contract.account_id().clone(), node.signer.clone())
                .send_to(&node.network)
                .await?
                .into_result()?;

            Ok(Self {
                node,
                bridge_contract,
            })
        }

        async fn create_funded_account(
            &self,
            name: &str,
            near_amount: u128,
        ) -> anyhow::Result<AccountId> {
            let account = self.node.create_account(name.parse().unwrap()).await?;
            self.node
                .send_near(&account, NearToken::from_near(near_amount))
                .await?;

            Ok(account)
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_apply_auto_promote_relayer(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        // Set a short waiting period for testing (1 second in nanoseconds)

        env.bridge_contract
            .call_function(
                "set_relayer_config",
                json!({
                    "stake_required": U128(1_000 * 10u128.pow(24)),
                    "waiting_period_ns": U64(1_000_000_000),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply
        let result = env
            .bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?;
        result.into_result()?;

        // Verify application exists
        let application: Option<serde_json::Value> = env
            .bridge_contract
            .call_function("get_relayer_application", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(application.is_some());

        // Before waiting period, relayer should not be trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(!is_trusted);

        // Fast forward past waiting period
        env.node.sandbox.fast_forward(100).await?;

        // After waiting period, relayer should be trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(is_trusted);

        // Verify stake is stored
        let stake: Option<U128> = env
            .bridge_contract
            .call_function("get_relayer_stake", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(stake.is_some());
        assert!(stake.unwrap().0 >= 1_000 * 10u128.pow(24));

        // Verify application is no longer pending
        let application: Option<serde_json::Value> = env
            .bridge_contract
            .call_function("get_relayer_application", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(application.is_none());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_apply_insufficient_stake(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply with insufficient stake (999 NEAR)
        let err = env
            .bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(999))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()
            .expect_err("the stake is too low")
            .to_string();

        assert!(
            err.contains("Insufficient stake for relayer application"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_not_trusted_before_waiting_period(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply
        env.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Relayer should not be trusted before waiting period elapses
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(!is_trusted);

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_dao_reject_application(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        let balance_before = env.node.balance(&applicant).await?;

        // Apply
        env.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        let balance_after_apply = env.node.balance(&applicant).await?;
        assert!(
            balance_before.as_yoctonear() - balance_after_apply.as_yoctonear()
                >= NearToken::from_near(1000).as_yoctonear()
        );

        // Create a separate DAO account and grant it the DAO role
        let dao_account = env.create_funded_account("dao-account", 10).await?;
        env.bridge_contract
            .call_function(
                "acl_grant_role",
                json!({
                    "role": "DAO",
                    "account_id": dao_account,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // DAO rejects
        let dao_balance_before_reject = env.node.balance(&dao_account).await?;
        env.bridge_contract
            .call_function(
                "reject_relayer_application",
                json!({"account_id": applicant}),
            )
            .transaction()
            .max_gas()
            .with_signer(dao_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Verify application is removed
        let application: Option<serde_json::Value> = env
            .bridge_contract
            .call_function("get_relayer_application", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(application.is_none());

        // Verify stake was NOT returned to applicant (goes to DAO/relayer manager).
        // The applicant's balance may increase slightly due to protocol rewards,
        // so we check that the bulk of the stake (1000 NEAR) was not refunded.
        let balance_after_reject = env.node.balance(&applicant).await?;
        assert!(
            balance_before.as_yoctonear() - balance_after_reject.as_yoctonear()
                >= NearToken::from_near(999).as_yoctonear(),
            "Applicant should not have received the stake back"
        );

        // Verify stake was transferred to DAO account
        let dao_balance_after_reject = env.node.balance(&dao_account).await?;
        assert!(dao_balance_after_reject.as_yoctonear() > dao_balance_before_reject.as_yoctonear());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_resign_relayer(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        // Set a short waiting period
        env.bridge_contract
            .call_function(
                "set_relayer_config",
                json!({
                    "stake_required": U128(1_000 * 10u128.pow(24)),
                    "waiting_period_ns": U64(1_000_000_000),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply
        env.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Wait past activation period
        env.node.sandbox.fast_forward(100).await?;

        // Verify relayer is now trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(is_trusted);

        let balance_before_resign = env.node.balance(&applicant).await?;

        // Resign
        env.bridge_contract
            .call_function("resign_trusted_relayer", ())
            .transaction()
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Verify relayer is no longer trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(!is_trusted);

        // Verify NEAR was returned
        let balance_after_resign = env.node.balance(&applicant).await?;
        assert!(balance_after_resign.as_yoctonear() > balance_before_resign.as_yoctonear());

        // Verify stake is removed
        let stake: Option<U128> = env
            .bridge_contract
            .call_function("get_relayer_stake", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(stake.is_none());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_resign_non_active_relayer_fails(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply
        env.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Try to resign before activation (should fail)
        let err = env
            .bridge_contract
            .call_function("resign_trusted_relayer", ())
            .transaction()
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()
            .expect_err("the relayer is not active yet")
            .to_string();

        assert!(
            err.contains("Relayer is not active yet"),
            "unexpected error: {err}"
        );

        // Verify the relayer application still exists
        let application: Option<serde_json::Value> = env
            .bridge_contract
            .call_function("get_relayer_application", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(application.is_some());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_dao_revoke_active_relayer(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        // Set a short waiting period
        env.bridge_contract
            .call_function(
                "set_relayer_config",
                json!({
                    "stake_required": U128(1_000 * 10u128.pow(24)),
                    "waiting_period_ns": U64(1_000_000_000),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        let applicant = env.create_funded_account("applicant", 2000).await?;

        // Apply
        env.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_near(1000))
            .max_gas()
            .with_signer(applicant.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Wait past activation period
        env.node.sandbox.fast_forward(100).await?;

        // Verify relayer is now trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(is_trusted);

        // Create a DAO account and grant it the DAO role
        let dao_account = env.create_funded_account("dao-account", 10).await?;
        env.bridge_contract
            .call_function(
                "acl_grant_role",
                json!({
                    "role": "DAO",
                    "account_id": dao_account,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // DAO revokes active relayer
        let dao_balance_before = env.node.balance(&dao_account).await?;
        env.bridge_contract
            .call_function(
                "reject_relayer_application",
                json!({"account_id": applicant}),
            )
            .transaction()
            .max_gas()
            .with_signer(dao_account.clone(), env.node.signer.clone())
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Verify relayer is no longer trusted
        let is_trusted: bool = env
            .bridge_contract
            .call_function("is_trusted_relayer", json!({"account_id": applicant}))
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        assert!(!is_trusted);

        // Verify stake was transferred to DAO account
        let dao_balance_after = env.node.balance(&dao_account).await?;
        assert!(dao_balance_after.as_yoctonear() > dao_balance_before.as_yoctonear());

        Ok(())
    }

    #[rstest]
    #[tokio::test]
    async fn test_set_relayer_config(
        #[from(locker_wasm)] locker: Vec<u8>,
        #[from(mock_prover_wasm)] prover: Vec<u8>,
    ) -> anyhow::Result<()> {
        let env = TestEnv::new(locker, prover).await?;

        // Verify defaults
        let config: serde_json::Value = env
            .bridge_contract
            .call_function("get_relayer_config", ())
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        let default_stake = (1_000u128 * 10u128.pow(24)).to_string();
        assert_eq!(config["stake_required"], json!(default_stake));
        assert_eq!(config["waiting_period_ns"], json!(U64(604_800_000_000_000)));

        // DAO updates config
        env.bridge_contract
            .call_function(
                "set_relayer_config",
                json!({
                    "stake_required": U128(500 * 10u128.pow(24)),
                    "waiting_period_ns": U64(86_400_000_000_000),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                env.bridge_contract.account_id().clone(),
                env.node.signer.clone(),
            )
            .send_to(&env.node.network)
            .await?
            .into_result()?;

        // Verify updated
        let config: serde_json::Value = env
            .bridge_contract
            .call_function("get_relayer_config", ())
            .read_only()
            .fetch_from(&env.node.network)
            .await?
            .data;
        let updated_stake = (500u128 * 10u128.pow(24)).to_string();
        assert_eq!(config["stake_required"], json!(updated_stake));
        assert_eq!(config["waiting_period_ns"], json!(U64(86_400_000_000_000)));

        Ok(())
    }
}

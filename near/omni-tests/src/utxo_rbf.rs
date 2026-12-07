#[cfg(test)]
mod tests {
    use near_sdk::serde_json::{json, Value};
    use near_workspaces::types::Gas;
    use omni_types::ChainKind;
    use rstest::rstest;

    use crate::environment::{TestEnvBuilder, TestEnvBuilderWithToken};
    use crate::helpers::tests::{build_artifacts, BuildArtifacts};

    const ORIGINAL_BTC_PENDING_VERIFY_ID: &str = "pending-verify-id";

    fn rbf_output() -> Value {
        json!([
            {
                "value": 10_000,
                "script_pubkey": "0014d85c2b71d0060b09c9886aeb815e50991dda124d",
            },
        ])
    }

    async fn call_rbf_increase_gas_fee(
        env: &TestEnvBuilderWithToken,
        chain_specific_data: &Option<Value>,
    ) -> anyhow::Result<near_workspaces::result::ExecutionFinalResult> {
        call_rbf_increase_gas_fee_with_gas(env, chain_specific_data, Gas::from_tgas(300)).await
    }

    async fn call_rbf_increase_gas_fee_with_gas(
        env: &TestEnvBuilderWithToken,
        chain_specific_data: &Option<Value>,
        gas: Gas,
    ) -> anyhow::Result<near_workspaces::result::ExecutionFinalResult> {
        // The bridge account is the DAO in the test environment.
        Ok(env
            .bridge_contract
            .call("rbf_increase_gas_fee")
            .args_json(json!({
                "chain_kind": ChainKind::Btc,
                "original_btc_pending_verify_id": ORIGINAL_BTC_PENDING_VERIFY_ID,
                "output": rbf_output(),
                "chain_specific_data": chain_specific_data,
            }))
            .gas(gas)
            .transact()
            .await?)
    }

    #[rstest]
    #[case::without_chain_specific_data(None)]
    #[case::with_chain_specific_data(Some(json!({
        "orchard_bundle_bytes": "CgsMDQ==",
        "expiry_height": 3_000_000,
    })))]
    #[tokio::test]
    async fn rbf_increase_gas_fee_forwards_args_to_connector(
        build_artifacts: &BuildArtifacts,
        #[case] chain_specific_data: Option<Value>,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        call_rbf_increase_gas_fee(&env, &chain_specific_data)
            .await?
            .into_result()?;

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .view("get_last_withdraw_rbf_args")
            .await?
            .json()?;

        assert_eq!(
            forwarded,
            Some(json!({
                "original_btc_pending_verify_id": ORIGINAL_BTC_PENDING_VERIFY_ID,
                "output": rbf_output(),
                "chain_specific_data": chain_specific_data,
            }))
        );

        Ok(())
    }

    #[rstest]
    #[case::missing_expiry_height(json!({ "orchard_bundle_bytes": "CgsMDQ==" }))]
    #[case::bundle_not_base64(json!({ "orchard_bundle_bytes": "not base64!", "expiry_height": 1 }))]
    #[tokio::test]
    async fn rbf_increase_gas_fee_rejects_malformed_chain_specific_data(
        build_artifacts: &BuildArtifacts,
        #[case] chain_specific_data: Value,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        let result = call_rbf_increase_gas_fee(&env, &Some(chain_specific_data)).await?;
        assert!(result.into_result().is_err());

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .view("get_last_withdraw_rbf_args")
            .await?
            .json()?;
        assert_eq!(
            forwarded, None,
            "malformed data must not reach the connector"
        );

        Ok(())
    }

    // The connector's Zcash `withdraw_rbf` reserves 138 TGas on its own, so a call with
    // too little gas must fail in the bridge, where the caller keeps the attached deposit.
    #[rstest]
    #[tokio::test]
    async fn rbf_increase_gas_fee_with_too_little_gas_fails_in_bridge(
        build_artifacts: &BuildArtifacts,
    ) -> anyhow::Result<()> {
        let env = TestEnvBuilder::new(build_artifacts.clone())
            .await?
            .with_utxo_token()
            .await?;

        let result = call_rbf_increase_gas_fee_with_gas(&env, &None, Gas::from_tgas(150)).await?;
        assert!(result.into_result().is_err());

        let forwarded: Option<Value> = env
            .utxo_connector
            .as_ref()
            .unwrap()
            .view("get_last_withdraw_rbf_args")
            .await?
            .json()?;
        assert_eq!(forwarded, None, "the call must not reach the connector");

        Ok(())
    }
}

use std::sync::Arc;

use near_api::{types::transaction::result::ExecutionSuccess, Contract, NetworkConfig, Signer};
use near_sandbox::{
    config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY, GenesisAccount, Sandbox, SandboxConfig,
};
use near_sdk::{AccountId, NearToken};
use serde_json::json;

/// A local node with the light client contract and an account that submits blocks to it.
pub struct TestEnv {
    /// The node stops when this is dropped.
    #[allow(dead_code)]
    pub sandbox: Sandbox,
    pub network: NetworkConfig,
    /// All sandbox accounts have the same key, so they share one signer.
    pub signer: Arc<Signer>,
    pub contract: Contract,
    pub user_account: AccountId,
}

impl TestEnv {
    pub async fn deploy(wasm: Vec<u8>) -> Result<Self, Box<dyn std::error::Error>> {
        let mut config = SandboxConfig::default();
        for id in ["light-client", "user"] {
            config.additional_accounts.push(GenesisAccount {
                balance: NearToken::from_near(100),
                ..GenesisAccount::default_with_name(id.parse()?)
            });
        }
        let sandbox = Sandbox::start_sandbox_with_config(config).await?;
        let network = NetworkConfig::from_rpc_url("sandbox", sandbox.rpc_addr.parse()?);
        let signer = Signer::from_secret_key(DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.parse()?)?;

        let contract = Contract("light-client".parse()?);
        Contract::deploy(contract.account_id().clone())
            .use_code(wasm)
            .without_init_call()
            .with_signer(signer.clone())
            .send_to(&network)
            .await?
            .into_result()?;

        Ok(Self {
            sandbox,
            network,
            signer,
            contract,
            user_account: "user".parse()?,
        })
    }

    /// Grant the `UnrestrictedSubmitBlocks` role to the user account so it passes the
    /// `#[trusted_relayer]` guard on `submit_blocks`. The contract itself is the
    /// super admin (set during `init`), so it can grant any role.
    pub async fn grant_relayer_role(&self) -> Result<ExecutionSuccess, Box<dyn std::error::Error>> {
        Ok(self
            .contract
            .call_function(
                "acl_grant_role",
                json!({
                    "role": "UnrestrictedSubmitBlocks",
                    "account_id": self.user_account,
                }),
            )
            .transaction()
            .with_signer(self.contract.account_id().clone(), self.signer.clone())
            .send_to(&self.network)
            .await?
            .into_result()?)
    }
}

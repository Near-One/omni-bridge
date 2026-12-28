use std::{cell::RefCell, str::FromStr, sync::Arc, time::Duration};

use anyhow::Ok;
use near_api::{
    advanced::{
        ExecuteSignedTransaction, RequestBuilder, TransactionStatusHandler, TransactionableOrSigned,
    },
    types::{PublicKey, TxExecutionStatus},
    Contract, NetworkConfig, Reference, Signer, Tokens, Transaction,
};
use near_sandbox::{
    config::{
        DEFAULT_GENESIS_ACCOUNT, DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY,
        DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY,
    },
    Sandbox,
};
use near_sdk::{
    borsh,
    json_types::{Base58CryptoHash, Base64VecU8, U128},
    serde_json::{self, json},
    AccountId, CryptoHash, NearToken,
};
use omni_types::{
    locker_args::{FinTransferArgs, StorageDepositAction},
    prover_result::{InitTransferMessage, ProverResult},
    BasicMetadata, ChainKind, Fee, OmniAddress,
};

use crate::helpers::tests::{
    account_n, eth_eoa_address, eth_factory_address, eth_token_address, get_bind_token_args,
    get_test_deploy_token_args, wasm_code_hash, BuildArtifacts, GLOBAL_STORAGE_COST_PER_BYTE,
    NEP141_DEPOSIT,
};

const PREV_LOCKER_WASM_FILEPATH: &str = "src/data/omni_bridge-0_4_18.wasm";
const DEFAULT_LOCKED_TOKENS: u128 = 1_000_000_000_000_000_000_000_000_000_000;

/// A local node and what `near-api` needs to use it.
pub struct Node {
    pub sandbox: Sandbox,
    pub network: NetworkConfig,
    /// All sandbox accounts have the same key, so they share one signer.
    pub signer: Arc<Signer>,
}

impl Node {
    pub async fn start() -> anyhow::Result<Self> {
        let sandbox = Sandbox::start_sandbox().await?;
        let network = NetworkConfig::from_rpc_url("sandbox", sandbox.rpc_addr.parse()?);
        let signer = Signer::from_secret_key(DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.parse()?)?;

        Ok(Self {
            sandbox,
            network,
            signer,
        })
    }

    /// Creates an account with 100 NEAR.
    pub async fn create_account(&self, id: AccountId) -> anyhow::Result<AccountId> {
        self.create_account_with_balance(id, NearToken::from_near(100))
            .await
    }

    pub async fn create_account_with_balance(
        &self,
        id: AccountId,
        balance: NearToken,
    ) -> anyhow::Result<AccountId> {
        self.sandbox
            .create_account(id.as_str().parse()?)
            .initial_balance(balance)
            .send()
            .await?;
        self.wait_for_key(&id).await?;

        Ok(id)
    }

    /// Adds the shared key to an account that was created by a contract.
    pub async fn add_key(&self, id: &AccountId) -> anyhow::Result<()> {
        self.sandbox
            .patch_state(id.as_str().parse()?)
            .with_default_access_key()
            .send()
            .await?;

        self.wait_for_key(id).await
    }

    /// `near-api` reads the nonce from the final block, and a state patch gets there later.
    async fn wait_for_key(&self, id: &AccountId) -> anyhow::Result<()> {
        let key: PublicKey = DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.parse()?;

        let mut attempts = 0;
        while let Err(err) = near_api::Account(id.clone())
            .access_key(key)
            .at(Reference::Final)
            .fetch_from(&self.network)
            .await
        {
            attempts += 1;
            anyhow::ensure!(attempts < 100, "no key of {id} in the final block: {err}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        Ok(())
    }

    /// Creates an account and deploys the contract to it.
    pub async fn deploy(&self, id: &str, wasm: &[u8]) -> anyhow::Result<Contract> {
        let id = self.create_account(id.parse()?).await?;
        self.upgrade(&id, wasm).await?;

        Ok(Contract(id))
    }

    /// Replaces the contract code and keeps the state.
    pub async fn upgrade(&self, id: &AccountId, wasm: &[u8]) -> anyhow::Result<()> {
        Contract::deploy(id.clone())
            .use_code(wasm.to_vec())
            .without_init_call()
            .with_signer(self.signer.clone())
            .send_to(&self.network)
            .await?
            .into_result()?;

        Ok(())
    }

    pub async fn send_near(&self, receiver: &AccountId, amount: NearToken) -> anyhow::Result<()> {
        Tokens::account(DEFAULT_GENESIS_ACCOUNT.as_str().parse()?)
            .send_to(receiver.clone())
            .near(amount)
            .with_signer(self.signer.clone())
            .send_to(&self.network)
            .await?
            .into_result()?;

        Ok(())
    }

    /// Sends a call that yields and waits only until it is included in a block.
    /// Returns the query for its final result.
    pub async fn send_yielding(
        &self,
        transaction: ExecuteSignedTransaction,
    ) -> anyhow::Result<RequestBuilder<TransactionStatusHandler>> {
        let transaction = transaction
            .wait_until(TxExecutionStatus::Included)
            .presign_with(&self.network)
            .await?;
        let TransactionableOrSigned::Signed((signed, _)) = &transaction.transaction else {
            anyhow::bail!("the transaction is not signed");
        };
        let result = Transaction::status_with_options(
            signed.transaction.signer_id().clone(),
            signed.get_hash(),
            TxExecutionStatus::Final,
        );
        let _ = transaction.send_to(&self.network).await?;

        Ok(result)
    }

    pub async fn balance(&self, id: &AccountId) -> anyhow::Result<NearToken> {
        let account = near_api::Account(id.clone())
            .view()
            .fetch_from(&self.network)
            .await?;

        Ok(account.data.amount)
    }
}

struct SetLockedTokenArgs {
    chain_kind: ChainKind,
    token_id: AccountId,
    amount: U128,
}

pub struct BridgeToken {
    pub is_deployed: bool,
    pub contract: Contract,
    pub eth_address: OmniAddress,
}

pub struct TestEnvBuilder {
    node: Node,
    build_artifacts: BuildArtifacts,
    deploy_old_version: bool,
}

pub struct TestEnvBuilderWithToken {
    pub node: Node,
    pub bridge_contract: Contract,
    pub token: BridgeToken,
    pub utxo_connector: Option<Contract>,
    build_artifacts: BuildArtifacts,
    token_transfer_nonce: RefCell<u64>,
}

impl TestEnvBuilder {
    pub async fn new(build_artifacts: BuildArtifacts) -> anyhow::Result<Self> {
        let node = Node::start().await?;

        Ok(Self {
            node,
            build_artifacts,
            deploy_old_version: false,
        })
    }

    pub fn deploy_old_version(mut self, deploy: bool) -> Self {
        self.deploy_old_version = deploy;
        self
    }

    pub async fn with_custom_wnear(self) -> anyhow::Result<TestEnvBuilderWithToken> {
        let token_contract = self.deploy_nep141_token("token").await?;

        let bridge_contract = self
            .deploy_bridge(Some(token_contract.account_id().clone()))
            .await?;

        add_factory(&self.node, &bridge_contract, eth_factory_address()).await?;

        bind_token(
            &self.node,
            &bridge_contract,
            &eth_token_address(),
            &eth_factory_address(),
            &token_contract,
            24,
        )
        .await?;

        self.node
            .send_near(token_contract.account_id(), NearToken::from_near(1))
            .await?;

        storage_deposit(&self.node, &token_contract, bridge_contract.account_id()).await?;

        if !self.deploy_old_version {
            set_locked_tokens(
                &self.node,
                &bridge_contract,
                vec![
                    SetLockedTokenArgs {
                        chain_kind: ChainKind::Eth,
                        token_id: token_contract.account_id().clone(),
                        amount: U128(DEFAULT_LOCKED_TOKENS),
                    },
                    SetLockedTokenArgs {
                        chain_kind: ChainKind::Base,
                        token_id: token_contract.account_id().clone(),
                        amount: U128(0),
                    },
                ],
            )
            .await?;
        }

        Ok(TestEnvBuilderWithToken {
            node: self.node,
            bridge_contract,
            token: BridgeToken {
                is_deployed: false,
                contract: token_contract,
                eth_address: eth_token_address(),
            },
            utxo_connector: None,
            build_artifacts: self.build_artifacts,
            token_transfer_nonce: RefCell::new(1),
        })
    }

    pub async fn with_native_nep141_token(
        self,
        destination_decimals: u8,
    ) -> anyhow::Result<TestEnvBuilderWithToken> {
        let bridge_contract = self.deploy_bridge(None).await?;

        let token_contract = self.deploy_nep141_token("token").await?;

        add_factory(&self.node, &bridge_contract, eth_factory_address()).await?;

        bind_token(
            &self.node,
            &bridge_contract,
            &eth_token_address(),
            &eth_factory_address(),
            &token_contract,
            destination_decimals,
        )
        .await?;

        self.node
            .send_near(token_contract.account_id(), NearToken::from_near(1))
            .await?;

        storage_deposit(&self.node, &token_contract, bridge_contract.account_id()).await?;

        if !self.deploy_old_version {
            set_locked_tokens(
                &self.node,
                &bridge_contract,
                vec![
                    SetLockedTokenArgs {
                        chain_kind: ChainKind::Eth,
                        token_id: token_contract.account_id().clone(),
                        amount: U128(DEFAULT_LOCKED_TOKENS),
                    },
                    SetLockedTokenArgs {
                        chain_kind: ChainKind::Base,
                        token_id: token_contract.account_id().clone(),
                        amount: U128(0),
                    },
                ],
            )
            .await?;
        }

        Ok(TestEnvBuilderWithToken {
            node: self.node,
            bridge_contract,
            token: BridgeToken {
                is_deployed: false,
                contract: token_contract,
                eth_address: eth_token_address(),
            },
            utxo_connector: None,
            build_artifacts: self.build_artifacts,
            token_transfer_nonce: RefCell::new(1),
        })
    }

    pub async fn with_bridged_token(self) -> anyhow::Result<TestEnvBuilderWithToken> {
        let bridge_contract = self.deploy_bridge(None).await?;
        let omni_token_code_hash = self.deploy_global_omni_token().await?;

        self.deploy_token_deployer(&bridge_contract, &omni_token_code_hash, ChainKind::Eth)
            .await?;

        add_factory(&self.node, &bridge_contract, eth_factory_address()).await?;

        let token_deploy_initiator = self.node.create_account(account_n(2)).await?;

        let required_storage: NearToken = bridge_contract
            .call_function("required_balance_for_deploy_token", ())
            .read_only()
            .fetch_from(&self.node.network)
            .await?
            .data;

        if !self.deploy_old_version {
            bridge_contract
                .call_function(
                    "acl_grant_role",
                    json!({
                        "role": "TokenDeployer",
                        "account_id": token_deploy_initiator,
                    }),
                )
                .transaction()
                .max_gas()
                .with_signer(
                    bridge_contract.account_id().clone(),
                    self.node.signer.clone(),
                )
                .send_to(&self.node.network)
                .await?
                .into_result()?;
        }

        bridge_contract
            .call_function_borsh(
                "deploy_token",
                get_test_deploy_token_args(
                    &eth_token_address(),
                    &eth_factory_address(),
                    &BasicMetadata {
                        name: "Test Token".to_string(),
                        symbol: "TEST".to_string(),
                        decimals: 18,
                    },
                ),
            )
            .transaction()
            .deposit(required_storage)
            .max_gas()
            .with_signer(token_deploy_initiator.clone(), self.node.signer.clone())
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        let token_contract = self
            .get_token_contract(&bridge_contract, &eth_token_address())
            .await?;

        self.node
            .send_near(token_contract.account_id(), NearToken::from_near(1))
            .await?;

        storage_deposit(&self.node, &token_contract, bridge_contract.account_id()).await?;

        if !self.deploy_old_version {
            set_locked_tokens(
                &self.node,
                &bridge_contract,
                vec![SetLockedTokenArgs {
                    chain_kind: ChainKind::Base,
                    token_id: token_contract.account_id().clone(),
                    amount: U128(0),
                }],
            )
            .await?;
        }

        Ok(TestEnvBuilderWithToken {
            node: self.node,
            bridge_contract,
            token: BridgeToken {
                is_deployed: true,
                contract: token_contract,
                eth_address: eth_token_address(),
            },
            utxo_connector: None,
            build_artifacts: self.build_artifacts,
            token_transfer_nonce: RefCell::new(1),
        })
    }

    pub async fn with_utxo_token(self) -> anyhow::Result<TestEnvBuilderWithToken> {
        let bridge_contract = self.deploy_bridge(None).await?;

        let token_contract = self.deploy_nep141_token("btc-token").await?;

        let utxo_connector = self
            .node
            .deploy("utxo-connector", &self.build_artifacts.mock_utxo_connector)
            .await?;

        utxo_connector
            .call_function(
                "new",
                json!({
                    "bridge_account": bridge_contract.account_id(),
                    "token_account": token_contract.account_id(),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                utxo_connector.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        bridge_contract
            .call_function(
                "add_utxo_chain_connector",
                json!({
                    "chain_kind": ChainKind::Btc,
                    "utxo_chain_connector_id": utxo_connector.account_id(),
                    "utxo_chain_token_id": token_contract.account_id(),
                    "decimals": 8,
                }),
            )
            .transaction()
            .deposit(NEP141_DEPOSIT.saturating_mul(3))
            .max_gas()
            .with_signer(
                bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        self.node
            .send_near(token_contract.account_id(), NearToken::from_near(1))
            .await?;

        storage_deposit(&self.node, &token_contract, bridge_contract.account_id()).await?;
        storage_deposit(&self.node, &token_contract, utxo_connector.account_id()).await?;

        // Transfer some NEAR to the connector for making cross-contract calls
        self.node
            .send_near(utxo_connector.account_id(), NearToken::from_yoctonear(1000))
            .await?;

        Ok(TestEnvBuilderWithToken {
            node: self.node,
            bridge_contract,
            token: BridgeToken {
                is_deployed: false,
                contract: token_contract,
                eth_address: OmniAddress::new_zero(ChainKind::Btc).unwrap(),
            },
            utxo_connector: Some(utxo_connector),
            build_artifacts: self.build_artifacts,
            token_transfer_nonce: RefCell::new(1),
        })
    }

    async fn deploy_token_deployer(
        &self,
        bridge_contract: &Contract,
        omni_token_code_hash: &CryptoHash,
        chain: ChainKind,
    ) -> anyhow::Result<()> {
        let global_code_hash = Base58CryptoHash::from(*omni_token_code_hash);

        let token_deployer = self
            .node
            .deploy("token-deployer", &self.build_artifacts.token_deployer)
            .await?;

        token_deployer
            .call_function(
                "new",
                json!({
                    "controller": bridge_contract.account_id(),
                    "dao": AccountId::from_str("dao.near").unwrap(),
                    "global_code_hash": global_code_hash,
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                token_deployer.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        bridge_contract
            .call_function(
                "add_token_deployer",
                json!({
                    "chain": chain,
                    "account_id": token_deployer.account_id(),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(())
    }

    async fn deploy_bridge(&self, wnear_account_id: Option<AccountId>) -> anyhow::Result<Contract> {
        let locker_wasm = if self.deploy_old_version {
            &std::fs::read(PREV_LOCKER_WASM_FILEPATH).unwrap()
        } else {
            &self.build_artifacts.locker
        };

        let prover_contract = self
            .node
            .deploy("prover", &self.build_artifacts.mock_prover)
            .await?;
        let bridge_contract = self.node.deploy("bridge", locker_wasm).await?;

        let mut args = serde_json::Map::new();
        args.insert("mpc_signer".to_string(), json!("mpc.testnet"));
        args.insert("nonce".to_string(), json!(U128(0)));
        args.insert(
            "wnear_account_id".to_string(),
            json!(wnear_account_id.unwrap_or("wnear.testnet".parse().unwrap())),
        );

        bridge_contract
            .call_function("new", json!(args))
            .transaction()
            .max_gas()
            .with_signer(
                bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        bridge_contract
            .call_function(
                "add_prover",
                json!({
                    "chain": "Eth",
                    "account_id": prover_contract.account_id(),
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(bridge_contract)
    }

    async fn deploy_global_omni_token(&self) -> anyhow::Result<CryptoHash> {
        let mock_global_contract_deployer = self
            .node
            .deploy(
                "global-deployer",
                &self.build_artifacts.mock_global_contract_deployer,
            )
            .await?;

        let omni_token_global_contract_id: AccountId = format!(
            "omni-token-global.{}",
            mock_global_contract_deployer.account_id()
        )
        .parse()?;
        let omni_token_code_hash = wasm_code_hash(&self.build_artifacts.omni_token);

        mock_global_contract_deployer
            .call_function(
                "deploy_global_contract",
                (
                    Base64VecU8::from(self.build_artifacts.omni_token.clone()),
                    &omni_token_global_contract_id,
                ),
            )
            .transaction()
            .max_gas()
            .deposit(
                GLOBAL_STORAGE_COST_PER_BYTE
                    .saturating_mul(self.build_artifacts.omni_token.len().try_into().unwrap()),
            )
            .with_signer(
                mock_global_contract_deployer.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(omni_token_code_hash)
    }

    async fn deploy_nep141_token(&self, id: &str) -> anyhow::Result<Contract> {
        let token_contract = self
            .node
            .deploy(id, &self.build_artifacts.mock_token)
            .await?;

        token_contract
            .call_function(
                "new_default_meta",
                json!({
                    "owner_id": token_contract.account_id(),
                    "total_supply": U128(u128::MAX)
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                token_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(token_contract)
    }

    async fn get_token_contract(
        &self,
        bridge_contract: &Contract,
        token_address: &OmniAddress,
    ) -> anyhow::Result<Contract> {
        let token_account_id: AccountId = bridge_contract
            .call_function(
                "get_token_id",
                json!({
                    "address": token_address
                }),
            )
            .read_only()
            .fetch_from(&self.node.network)
            .await?
            .data;

        // The bridge created this account without keys, but the tests also call the token from it.
        self.node.add_key(&token_account_id).await?;

        Ok(Contract(token_account_id))
    }
}

impl TestEnvBuilderWithToken {
    pub async fn setup_trusted_relayer(&self, relayer_id: AccountId) -> anyhow::Result<AccountId> {
        let relayer_account = self.create_account(relayer_id).await?;

        self.bridge_contract
            .call_function(
                "set_relayer_config",
                json!({
                    "stake_required": "1",
                    "waiting_period_ns": "0",
                }),
            )
            .transaction()
            .max_gas()
            .with_signer(
                self.bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        self.bridge_contract
            .call_function("apply_for_trusted_relayer", ())
            .transaction()
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .with_signer(relayer_account.clone(), self.node.signer.clone())
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(relayer_account)
    }

    pub async fn storage_deposit(&self, account_id: &AccountId) -> anyhow::Result<()> {
        storage_deposit(&self.node, &self.token.contract, account_id).await?;

        Ok(())
    }

    pub async fn omni_storage_deposit(
        &self,
        account_id: &AccountId,
        amount: u128,
    ) -> anyhow::Result<()> {
        self.bridge_contract
            .call_function(
                "storage_deposit",
                json!({
                    "account_id": account_id,
                }),
            )
            .transaction()
            .deposit(NearToken::from_yoctonear(amount))
            .max_gas()
            .with_signer(
                self.bridge_contract.account_id().clone(),
                self.node.signer.clone(),
            )
            .send_to(&self.node.network)
            .await?
            .into_result()?;

        Ok(())
    }

    pub async fn mint_tokens(&self, recipient: &AccountId, amount: u128) -> anyhow::Result<()> {
        if self.token.is_deployed {
            let storage_deposit_actions = vec![StorageDepositAction {
                token_id: self.token.contract.account_id().clone(),
                account_id: recipient.clone(),
                storage_deposit_amount: None,
            }];

            let required_deposit_for_fin_transfer: NearToken = self
                .bridge_contract
                .call_function("required_balance_for_fin_transfer", ())
                .read_only()
                .fetch_from(&self.node.network)
                .await?
                .data;

            // Simulate finalization of transfer through locker
            self.bridge_contract
                .call_function_borsh(
                    "fin_transfer",
                    FinTransferArgs {
                        chain_kind: ChainKind::Eth,
                        storage_deposit_actions,
                        prover_args: borsh::to_vec(&ProverResult::InitTransfer(
                            InitTransferMessage {
                                origin_nonce: {
                                    let current_nonce = *self.token_transfer_nonce.borrow();
                                    current_nonce
                                },
                                token: self.token.eth_address.clone(),
                                recipient: OmniAddress::Near(recipient.clone()),
                                amount: U128(amount),
                                fee: Fee {
                                    fee: U128(0),
                                    native_fee: U128(0),
                                },
                                sender: eth_eoa_address(),
                                msg: String::default(),
                                emitter_address: eth_factory_address(),
                            },
                        ))?,
                    },
                )
                .transaction()
                .deposit(required_deposit_for_fin_transfer)
                .max_gas()
                .with_signer(
                    self.bridge_contract.account_id().clone(),
                    self.node.signer.clone(),
                )
                .send_to(&self.node.network)
                .await?
                .into_result()?;

            *self.token_transfer_nonce.borrow_mut() += 1;
        } else {
            self.token
                .contract
                .call_function(
                    "ft_transfer",
                    json!({
                        "receiver_id": recipient.clone(),
                        "amount": U128(amount),
                        "memo": None::<String>,
                    }),
                )
                .transaction()
                .deposit(NearToken::from_yoctonear(1))
                .max_gas()
                .with_signer(
                    self.token.contract.account_id().clone(),
                    self.node.signer.clone(),
                )
                .send_to(&self.node.network)
                .await?
                .into_result()?;
        }

        Ok(())
    }

    pub async fn create_account(&self, id: AccountId) -> anyhow::Result<AccountId> {
        self.node.create_account(id).await
    }

    pub async fn deploy_mock_receiver(&self) -> anyhow::Result<Contract> {
        let token_receiver = self
            .node
            .deploy("token-receiver", &self.build_artifacts.mock_token_receiver)
            .await?;
        Ok(token_receiver)
    }
}

async fn bind_token(
    node: &Node,
    bridge_contract: &Contract,
    token_address: &OmniAddress,
    factory_address: &OmniAddress,
    token_contract: &Contract,
    destination_decimals: u8,
) -> anyhow::Result<()> {
    let required_deposit_for_bind_token = bridge_contract
        .call_function("required_balance_for_bind_token", ())
        .read_only()
        .fetch_from(&node.network)
        .await?
        .data;

    bridge_contract
        .call_function_borsh(
            "bind_token",
            get_bind_token_args(
                token_contract.account_id(),
                token_address,
                factory_address,
                destination_decimals,
                24,
            ),
        )
        .transaction()
        .deposit(required_deposit_for_bind_token)
        .max_gas()
        .with_signer(bridge_contract.account_id().clone(), node.signer.clone())
        .send_to(&node.network)
        .await?
        .into_result()?;

    Ok(())
}

async fn add_factory(
    node: &Node,
    bridge_contract: &Contract,
    factory_address: OmniAddress,
) -> anyhow::Result<()> {
    bridge_contract
        .call_function(
            "add_factory",
            json!({
                "address": factory_address,
            }),
        )
        .transaction()
        .max_gas()
        .with_signer(bridge_contract.account_id().clone(), node.signer.clone())
        .send_to(&node.network)
        .await?
        .into_result()?;

    Ok(())
}

async fn storage_deposit(
    node: &Node,
    token_contract: &Contract,
    account_id: &AccountId,
) -> anyhow::Result<()> {
    token_contract
        .call_function(
            "storage_deposit",
            json!({
                "account_id": account_id,
                "registration_only": true,
            }),
        )
        .transaction()
        .deposit(NEP141_DEPOSIT)
        .max_gas()
        .with_signer(token_contract.account_id().clone(), node.signer.clone())
        .send_to(&node.network)
        .await?
        .into_result()?;

    Ok(())
}

async fn set_locked_tokens(
    node: &Node,
    bridge_contract: &Contract,
    args: Vec<SetLockedTokenArgs>,
) -> anyhow::Result<()> {
    bridge_contract
        .call_function(
            "set_locked_tokens",
            json!({
                "args": args.into_iter().map(|arg| {
                    json!({
                        "chain_kind": arg.chain_kind,
                        "token_id": arg.token_id,
                        "amount": arg.amount,
                    })
                }).collect::<Vec<_>>()
            }),
        )
        .transaction()
        .max_gas()
        .with_signer(bridge_contract.account_id().clone(), node.signer.clone())
        .send_to(&node.network)
        .await?
        .into_result()?;

    Ok(())
}

use borsh::BorshDeserialize;

use near_mpc_sdk::near_mpc_contract_interface::types::{
    AptosAddress, AptosEvent, AptosExtractedValue, AptosExtractor, AptosFinality, AptosRpcRequest,
    AptosTxId, EvmExtractedValue, EvmExtractor, EvmFinality, EvmLog, EvmRpcRequest, EvmTxId,
    ExtractedValue, ForeignChainRpcRequest, ForeignTxSignPayload, ForeignTxSignPayloadV1, Hash160,
    Hash256, StarknetExtractedValue, StarknetExtractor, StarknetFelt, StarknetFinality,
    StarknetLog, StarknetRpcRequest, StarknetTxId, SvmFinality, SvmRpcRequest, SvmTxId,
};

use near_sdk::base64::Engine;
use omni_types::prover_args::MpcVerifyProofArgs;
use omni_types::prover_result::{ProofKind, ProverResult};

use omni_types::{ChainKind, OmniAddress, H256};

use crate::{evm_log_to_rlp, usd_value, FastFinality, MpcFinality, MpcOmniProver, Role};
use near_plugins::AccessControllable;
use near_sdk::json_types::U128;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::testing_env;
use omni_types::prover_result::InitTransferMessage;
use omni_types::Fee;

fn test_aptos_request() -> AptosRpcRequest {
    AptosRpcRequest {
        tx_id: AptosTxId([0xcc; 32]),
        finality: AptosFinality::Committed,
        extractors: [AptosExtractor::Event { event_index: 0 }].into(),
    }
}

/// An `InitTransfer` Aptos event whose `data` follows the Aptos fullnode REST
/// API JSON conventions (u64/u128 as strings, address/vector<u8> as 0x-hex).
fn test_aptos_init_transfer_event() -> AptosEvent {
    AptosEvent {
        account_address: AptosAddress([0x05; 32]),
        sequence_number: 0,
        type_tag: "0x1::omni_bridge::InitTransfer".to_string(),
        data: r#"{"sender":"0x1","token_address":"0xa","origin_nonce":"7","amount":"1000","fee":"10","native_fee":"5","recipient":"near:frolik.testnet","message":"0x"}"#.to_string(),
    }
}

#[test]
fn test_request_to_chain_kind_aptos() {
    let request = ForeignChainRpcRequest::Aptos(test_aptos_request());
    assert_eq!(
        MpcOmniProver::request_to_chain_kind(&request),
        Some(ChainKind::Aptos)
    );
}

#[test]
fn test_request_matches_finality_aptos_match() {
    let request = ForeignChainRpcRequest::Aptos(test_aptos_request());
    assert!(MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Aptos(AptosFinality::Committed)
    ));
}

#[test]
fn test_request_matches_finality_aptos_cross_chain_mismatch() {
    let aptos_request = ForeignChainRpcRequest::Aptos(test_aptos_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &aptos_request,
        &MpcFinality::Evm(EvmFinality::Finalized)
    ));

    let evm_request = ForeignChainRpcRequest::Ethereum(test_evm_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &evm_request,
        &MpcFinality::Aptos(AptosFinality::Committed)
    ));
}

#[test]
fn test_aptos_sign_payload_roundtrip() {
    let payload = ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Aptos(test_aptos_request()),
        values: vec![ExtractedValue::AptosExtractedValue(
            AptosExtractedValue::Event(test_aptos_init_transfer_event()),
        )],
    });

    let bytes = borsh::to_vec(&payload).unwrap();
    let deserialized = ForeignTxSignPayload::try_from_slice(&bytes).unwrap();
    assert_eq!(
        payload.compute_msg_hash().unwrap().0,
        deserialized.compute_msg_hash().unwrap().0
    );
}

#[test]
fn test_parse_aptos_result_init_transfer() {
    let payload = ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Aptos(test_aptos_request()),
        values: vec![ExtractedValue::AptosExtractedValue(
            AptosExtractedValue::Event(test_aptos_init_transfer_event()),
        )],
    };

    let result = MpcOmniProver::parse_aptos_result(ProofKind::InitTransfer, &payload).unwrap();
    match result {
        ProverResult::InitTransfer(m) => {
            assert_eq!(m.origin_nonce, 7);
            assert_eq!(m.amount.0, 1000);
            assert_eq!(m.fee.fee.0, 10);
            assert_eq!(m.recipient.to_string(), "near:frolik.testnet");
            // Emitter is the module address from the event type_tag ("0x1::omni_bridge::..."),
            // NOT the GUID account_address (which is the 0x0 placeholder for module events).
            let mut expected_emitter = [0u8; 32];
            expected_emitter[31] = 1;
            assert_eq!(
                m.emitter_address,
                OmniAddress::Aptos(H256(expected_emitter))
            );
        }
        _ => panic!("expected InitTransfer"),
    }
}

#[test]
fn test_parse_aptos_result_rejects_non_aptos_value() {
    // An EVM value in an Aptos dispatch must be rejected (no Aptos event present).
    let payload = ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Aptos(test_aptos_request()),
        values: vec![ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(
            test_evm_log(),
        ))],
    };
    assert!(MpcOmniProver::parse_aptos_result(ProofKind::InitTransfer, &payload).is_err());
}

fn hex_to_hash256(hex_str: &str) -> Hash256 {
    let bytes: [u8; 32] = hex::decode(hex_str).unwrap().try_into().unwrap();
    Hash256(bytes)
}

fn hex_to_hash160(hex_str: &str) -> Hash160 {
    let bytes: [u8; 20] = hex::decode(hex_str).unwrap().try_into().unwrap();
    Hash160(bytes)
}

fn test_evm_log() -> EvmLog {
    EvmLog {
        removed: false,
        log_index: 0,
        transaction_index: 0,
        transaction_hash: Hash256([1u8; 32]),
        block_hash: Hash256([2u8; 32]),
        block_number: 100,
        address: Hash160([3u8; 20]),
        data: "0x".to_string(),
        topics: vec![],
    }
}

/// Real InitTransfer log from Abstract testnet tx:
/// https://sepolia.abscan.org/tx/0x8d286a01fa892903128228cdca896de68c7b774ccbd1b46b25867ef9499c6fc3
/// Log index 3 — InitTransfer event from bridge contract 0x1a7Eba78B12F2A82D812f25155e6c7FC2aB1eD32
/// initTransfer(tokenAddress=0x6641415a..., amount=1, fee=0, nativeFee=0, recipient="near:frolik.testnet")
fn abs_testnet_evm_log() -> EvmLog {
    EvmLog {
        removed: false,
        log_index: 3,
        transaction_index: 0,
        transaction_hash: hex_to_hash256(
            "8d286a01fa892903128228cdca896de68c7b774ccbd1b46b25867ef9499c6fc3",
        ),
        block_hash: hex_to_hash256(
            "45471ca1210369f7e2062ea93a4a173c4573460497f01303bc3b6c8b6a84dec1",
        ),
        block_number: 0xfee757,
        address: hex_to_hash160("1a7eba78b12f2a82d812f25155e6c7fc2ab1ed32"),
        data: "0x00000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000e000000000000000000000000000000000000000000000000000000000000000136e6561723a66726f6c696b2e746573746e6574000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        topics: vec![
            hex_to_hash256(
                "aa7e1f77d43faa300bc5ae8f012f0b7cf80174f4c0b1cffeab250cb4966bb88c",
            ),
            hex_to_hash256(
                "000000000000000000000000cf6462b9fce5af3e6c660c83453eca18ff468773",
            ),
            hex_to_hash256(
                "0000000000000000000000006641415a61bce80d97a715054d1334360ab833eb",
            ),
            hex_to_hash256(
                "0000000000000000000000000000000000000000000000000000000000000001",
            ),
        ],
    }
}

fn abs_testnet_tx_id() -> EvmTxId {
    let bytes: [u8; 32] =
        hex::decode("8d286a01fa892903128228cdca896de68c7b774ccbd1b46b25867ef9499c6fc3")
            .unwrap()
            .try_into()
            .unwrap();
    EvmTxId(bytes)
}

fn test_evm_request() -> EvmRpcRequest {
    EvmRpcRequest {
        tx_id: EvmTxId([0xab; 32]),
        extractors: [EvmExtractor::Log { log_index: 0 }].into(),
        finality: EvmFinality::Finalized,
    }
}

fn abs_testnet_evm_request() -> EvmRpcRequest {
    EvmRpcRequest {
        tx_id: abs_testnet_tx_id(),
        extractors: [EvmExtractor::Log { log_index: 3 }].into(),
        finality: EvmFinality::Latest,
    }
}

fn test_starknet_request() -> StarknetRpcRequest {
    StarknetRpcRequest {
        tx_id: StarknetTxId(StarknetFelt([0xcc; 32])),
        finality: StarknetFinality::AcceptedOnL1,
        extractors: [StarknetExtractor::Log { log_index: 0 }].into(),
    }
}

fn test_sign_payload() -> ForeignTxSignPayload {
    ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Abstract(test_evm_request()),
        values: vec![ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(
            test_evm_log(),
        ))],
    })
}

#[test]
fn test_payload_hash_computation() {
    let payload = test_sign_payload();
    let hash = payload.compute_msg_hash().unwrap();
    assert_eq!(hash.0.len(), 32);

    let hash2 = payload.compute_msg_hash().unwrap();
    assert_eq!(hash.0, hash2.0);
}

#[test]
fn test_payload_serialization_roundtrip() {
    let payload = test_sign_payload();
    let bytes = borsh::to_vec(&payload).unwrap();
    let deserialized = ForeignTxSignPayload::try_from_slice(&bytes).unwrap();

    let original_hash = payload.compute_msg_hash().unwrap();
    let roundtrip_hash = deserialized.compute_msg_hash().unwrap();
    assert_eq!(original_hash.0, roundtrip_hash.0);
}

#[test]
fn test_evm_log_to_rlp_basic() {
    let log = test_evm_log();
    let rlp_bytes = evm_log_to_rlp(&log).unwrap();
    assert!(!rlp_bytes.is_empty());
}

#[test]
fn test_evm_log_to_rlp_with_data() {
    let log = EvmLog {
        removed: false,
        log_index: 5,
        transaction_index: 2,
        transaction_hash: Hash256([0xaa; 32]),
        block_hash: Hash256([0xbb; 32]),
        block_number: 12345,
        address: Hash160([0xcc; 20]),
        data: "0xdeadbeef".to_string(),
        topics: vec![Hash256([0x11; 32]), Hash256([0x22; 32])],
    };

    let rlp_bytes = evm_log_to_rlp(&log).unwrap();
    assert!(!rlp_bytes.is_empty());
}

#[test]
fn test_evm_log_to_rlp_without_0x_prefix() {
    let log = EvmLog {
        removed: false,
        log_index: 0,
        transaction_index: 0,
        transaction_hash: Hash256([0; 32]),
        block_hash: Hash256([0; 32]),
        block_number: 0,
        address: Hash160([0; 20]),
        data: "deadbeef".to_string(),
        topics: vec![],
    };

    let rlp_bytes = evm_log_to_rlp(&log).unwrap();
    assert!(!rlp_bytes.is_empty());
}

#[test]
fn test_mpc_verify_proof_args_serialization() {
    let payload = test_sign_payload();
    let payload_bytes = borsh::to_vec(&payload).unwrap();

    let args = MpcVerifyProofArgs {
        proof_kind: ProofKind::InitTransfer,
        sign_payload: payload_bytes.clone(),
    };

    let serialized = borsh::to_vec(&args).unwrap();
    let deserialized = MpcVerifyProofArgs::try_from_slice(&serialized).unwrap();

    assert_eq!(deserialized.sign_payload, payload_bytes);
    assert_eq!(deserialized.proof_kind, ProofKind::InitTransfer);
}

#[test]
fn test_payload_hash_mismatch_detected() {
    let payload = test_sign_payload();
    let computed_hash = payload.compute_msg_hash().unwrap();
    let wrong_hash = [0xffu8; 32];
    assert_ne!(
        computed_hash.0, wrong_hash,
        "Computed hash must differ from forged hash"
    );
}

#[test]
fn test_forged_payload_produces_different_hash() {
    let original_payload = test_sign_payload();
    let original_hash = original_payload.compute_msg_hash().unwrap();

    let forged_payload = ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Ethereum(test_evm_request()),
        values: vec![ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(
            test_evm_log(),
        ))],
    });
    let forged_hash = forged_payload.compute_msg_hash().unwrap();

    assert_ne!(
        original_hash.0, forged_hash.0,
        "Different chain requests must produce different hashes"
    );
}

#[test]
fn test_request_to_chain_kind_ethereum() {
    let request = ForeignChainRpcRequest::Ethereum(test_evm_request());
    assert_eq!(
        MpcOmniProver::request_to_chain_kind(&request),
        Some(ChainKind::Eth)
    );
}

#[test]
fn test_request_to_chain_kind_abstract() {
    let request = ForeignChainRpcRequest::Abstract(test_evm_request());
    assert_eq!(
        MpcOmniProver::request_to_chain_kind(&request),
        Some(ChainKind::Abs)
    );
}

fn evm_requests_with_chain_kind() -> [(ForeignChainRpcRequest, ChainKind); 6] {
    [
        (
            ForeignChainRpcRequest::Avalanche(test_evm_request()),
            ChainKind::Avax,
        ),
        (
            ForeignChainRpcRequest::Arbitrum(test_evm_request()),
            ChainKind::Arb,
        ),
        (
            ForeignChainRpcRequest::Polygon(test_evm_request()),
            ChainKind::Pol,
        ),
        (
            ForeignChainRpcRequest::HyperEvm(test_evm_request()),
            ChainKind::HyperEvm,
        ),
        (
            ForeignChainRpcRequest::Base(test_evm_request()),
            ChainKind::Base,
        ),
        (
            ForeignChainRpcRequest::Bnb(test_evm_request()),
            ChainKind::Bnb,
        ),
    ]
}

#[test]
fn test_request_to_chain_kind_evm_chains() {
    for (request, chain_kind) in evm_requests_with_chain_kind() {
        assert_eq!(
            MpcOmniProver::request_to_chain_kind(&request),
            Some(chain_kind)
        );
    }
}

#[test]
fn test_request_matches_finality_evm_chains() {
    for (request, chain_kind) in evm_requests_with_chain_kind() {
        assert!(
            MpcOmniProver::request_matches_finality(
                &request,
                &MpcFinality::Evm(EvmFinality::Finalized)
            ),
            "{chain_kind:?} should match its request finality"
        );
        assert!(
            !MpcOmniProver::request_matches_finality(
                &request,
                &MpcFinality::Evm(EvmFinality::Latest)
            ),
            "{chain_kind:?} should reject a different finality"
        );
    }
}

#[test]
fn test_request_to_chain_kind_starknet() {
    let request = ForeignChainRpcRequest::Starknet(test_starknet_request());
    assert_eq!(
        MpcOmniProver::request_to_chain_kind(&request),
        Some(ChainKind::Strk)
    );
}

#[test]
fn test_request_to_chain_kind_unsupported() {
    let solana_request = ForeignChainRpcRequest::Solana(SvmRpcRequest {
        tx_id: SvmTxId([0u8; 64]),
        finality: SvmFinality::Confirmed,
        extractors: [].into(),
    });
    assert_eq!(MpcOmniProver::request_to_chain_kind(&solana_request), None);
}

#[test]
fn test_request_matches_finality_ethereum_match() {
    let request = ForeignChainRpcRequest::Ethereum(test_evm_request());
    assert!(MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Finalized)
    ));
}

#[test]
fn test_request_matches_finality_abstract_match() {
    let request = ForeignChainRpcRequest::Abstract(abs_testnet_evm_request());
    assert!(MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Latest)
    ));
}

#[test]
fn test_request_matches_finality_ethereum_mismatch() {
    let request = ForeignChainRpcRequest::Ethereum(test_evm_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Latest)
    ));
    assert!(!MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Safe)
    ));
}

#[test]
fn test_request_matches_finality_abstract_mismatch() {
    let request = ForeignChainRpcRequest::Abstract(abs_testnet_evm_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Finalized)
    ));
    assert!(!MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Evm(EvmFinality::Safe)
    ));
}

#[test]
fn test_request_matches_finality_starknet_match() {
    let request = ForeignChainRpcRequest::Starknet(test_starknet_request());
    assert!(MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Starknet(StarknetFinality::AcceptedOnL1)
    ));
}

#[test]
fn test_request_matches_finality_starknet_mismatch() {
    let request = ForeignChainRpcRequest::Starknet(test_starknet_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &request,
        &MpcFinality::Starknet(StarknetFinality::AcceptedOnL2)
    ));
}

#[test]
fn test_request_matches_finality_cross_chain_mismatch() {
    let evm_request = ForeignChainRpcRequest::Ethereum(test_evm_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &evm_request,
        &MpcFinality::Starknet(StarknetFinality::AcceptedOnL1)
    ));

    let strk_request = ForeignChainRpcRequest::Starknet(test_starknet_request());
    assert!(!MpcOmniProver::request_matches_finality(
        &strk_request,
        &MpcFinality::Evm(EvmFinality::Finalized)
    ));
}

#[test]
fn test_request_matches_finality_non_evm_returns_false() {
    let solana_request = ForeignChainRpcRequest::Solana(SvmRpcRequest {
        tx_id: SvmTxId([0u8; 64]),
        finality: SvmFinality::Confirmed,
        extractors: [].into(),
    });

    assert!(!MpcOmniProver::request_matches_finality(
        &solana_request,
        &MpcFinality::Evm(EvmFinality::Latest)
    ));
    assert!(!MpcOmniProver::request_matches_finality(
        &solana_request,
        &MpcFinality::Starknet(StarknetFinality::AcceptedOnL1)
    ));
}

#[test]
fn test_starknet_sign_payload_roundtrip() {
    let payload = ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Starknet(test_starknet_request()),
        values: vec![ExtractedValue::StarknetExtractedValue(
            StarknetExtractedValue::Log(StarknetLog {
                block_hash: StarknetFelt([0x01; 32]),
                block_number: 100,
                data: vec![StarknetFelt([0x02; 32])],
                from_address: StarknetFelt([0x03; 32]),
                keys: vec![StarknetFelt([0x04; 32])],
            }),
        )],
    });

    let bytes = borsh::to_vec(&payload).unwrap();
    let deserialized = ForeignTxSignPayload::try_from_slice(&bytes).unwrap();

    let hash1 = payload.compute_msg_hash().unwrap();
    let hash2 = deserialized.compute_msg_hash().unwrap();
    assert_eq!(hash1.0, hash2.0);
}

#[test]
fn test_abs_testnet_verify_proof_args() {
    let request = abs_testnet_evm_request();

    let sign_payload = ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Abstract(request),
        values: vec![ExtractedValue::EvmExtractedValue(EvmExtractedValue::Log(
            abs_testnet_evm_log(),
        ))],
    });

    let args = MpcVerifyProofArgs {
        proof_kind: ProofKind::InitTransfer,
        sign_payload: borsh::to_vec(&sign_payload).unwrap(),
    };

    // Verify serialization roundtrip
    let inner_bytes = borsh::to_vec(&args).unwrap();
    let deserialized = MpcVerifyProofArgs::try_from_slice(&inner_bytes).unwrap();
    assert_eq!(deserialized.proof_kind, ProofKind::InitTransfer);

    // Verify payload hash is deterministic
    let payload_from_args =
        ForeignTxSignPayload::try_from_slice(&deserialized.sign_payload).unwrap();
    let hash1 = sign_payload.compute_msg_hash().unwrap();
    let hash2 = payload_from_args.compute_msg_hash().unwrap();
    assert_eq!(hash1.0, hash2.0);

    let call_bytes = borsh::to_vec(&inner_bytes).unwrap();
    let base64_encoded = near_sdk::base64::engine::general_purpose::STANDARD.encode(&call_bytes);

    assert!(!base64_encoded.is_empty());
}

fn hex_to_starknet_felt(hex_str: &str) -> StarknetFelt {
    let stripped = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let padded = if stripped.len() % 2 == 1 {
        format!("0{stripped}")
    } else {
        stripped.to_string()
    };
    let bytes = hex::decode(&padded).unwrap();
    let mut felt = [0u8; 32];
    felt[32 - bytes.len()..].copy_from_slice(&bytes);
    StarknetFelt(felt)
}

/// Real InitTransfer event from Starknet sepolia tx:
/// https://sepolia.starkscan.co/tx/0x0592d937f74565b8c42c5603083e5536fdcd8e585b5fef5cd5c2c04b65cd80e5
/// Event index 3 from bridge contract `0x05a0ad01b...98bdc8f`
/// `initTransfer`(token=STRK, sender=`0x01bc36c7a...`, amount=10, recipient="near:frolik.testnet")
fn starknet_sepolia_log() -> StarknetLog {
    StarknetLog {
        block_hash: hex_to_starknet_felt(
            "0x05eed39a16c3695b707b24ee75c43c0dc0ce94d07d73f39473d6871a60fd07a7",
        ),
        block_number: 6_389_548,
        from_address: hex_to_starknet_felt(
            "0x05a0ad01b18eba34432d22e4cb5c987560cae87a785b494ed58d9553a98bdc8f",
        ),
        keys: vec![
            hex_to_starknet_felt(
                "0xdf95b9d93d8073acda8a048cb25360af6f665c6dfd33d86af06c20b4573c75",
            ),
            hex_to_starknet_felt(
                "0x1bc36c7a215b86ea1d8943d2addbfdd767d5d8ff1258cb03fc40f6d69e6008",
            ),
            hex_to_starknet_felt(
                "0x4718f5a0fc34cc1af16a1cdee98ffb20c31f5cd61d6ab07201858f4287c938d",
            ),
            hex_to_starknet_felt("0x1"),
        ],
        data: vec![
            hex_to_starknet_felt("0x0a"),
            hex_to_starknet_felt("0x0"),
            hex_to_starknet_felt("0x0"),
            hex_to_starknet_felt("0x0"),
            hex_to_starknet_felt("0x6e6561723a66726f6c696b2e746573746e6574"),
            hex_to_starknet_felt("0x13"),
            hex_to_starknet_felt("0x0"),
            hex_to_starknet_felt("0x0"),
            hex_to_starknet_felt("0x0"),
        ],
    }
}

fn starknet_sepolia_request() -> StarknetRpcRequest {
    StarknetRpcRequest {
        tx_id: StarknetTxId(hex_to_starknet_felt(
            "0x0592d937f74565b8c42c5603083e5536fdcd8e585b5fef5cd5c2c04b65cd80e5",
        )),
        finality: StarknetFinality::AcceptedOnL2,
        extractors: [StarknetExtractor::Log { log_index: 3 }].into(),
    }
}

#[test]
fn test_starknet_sepolia_verify_proof_args() {
    let request = starknet_sepolia_request();

    let starknet_log = starknet_sepolia_log();
    let sign_payload = ForeignTxSignPayload::V1(ForeignTxSignPayloadV1 {
        request: ForeignChainRpcRequest::Starknet(request),
        values: vec![ExtractedValue::StarknetExtractedValue(
            StarknetExtractedValue::Log(starknet_log),
        )],
    });

    let args = MpcVerifyProofArgs {
        proof_kind: ProofKind::InitTransfer,
        sign_payload: borsh::to_vec(&sign_payload).unwrap(),
    };

    let inner_bytes = borsh::to_vec(&args).unwrap();
    let deserialized = MpcVerifyProofArgs::try_from_slice(&inner_bytes).unwrap();
    assert_eq!(deserialized.proof_kind, ProofKind::InitTransfer);

    let payload_from_args =
        ForeignTxSignPayload::try_from_slice(&deserialized.sign_payload).unwrap();
    let hash1 = sign_payload.compute_msg_hash().unwrap();
    let hash2 = payload_from_args.compute_msg_hash().unwrap();
    assert_eq!(hash1.0, hash2.0);

    let call_bytes = borsh::to_vec(&inner_bytes).unwrap();
    let base64_encoded = near_sdk::base64::engine::general_purpose::STANDARD.encode(&call_bytes);

    assert!(!base64_encoded.is_empty());
}

#[test]
fn test_init_default_finalities() {
    let prover = MpcOmniProver::init("v1.signer".parse().unwrap());

    for (chain_kind, finality) in [
        (ChainKind::Abs, MpcFinality::Evm(EvmFinality::Latest)),
        (ChainKind::Avax, MpcFinality::Evm(EvmFinality::Finalized)),
        (ChainKind::Arb, MpcFinality::Evm(EvmFinality::Safe)),
        (ChainKind::Pol, MpcFinality::Evm(EvmFinality::Finalized)),
        (
            ChainKind::HyperEvm,
            MpcFinality::Evm(EvmFinality::Finalized),
        ),
        (ChainKind::Base, MpcFinality::Evm(EvmFinality::Safe)),
        (ChainKind::Bnb, MpcFinality::Evm(EvmFinality::Finalized)),
        (
            ChainKind::Strk,
            MpcFinality::Starknet(StarknetFinality::AcceptedOnL2),
        ),
        (
            ChainKind::Aptos,
            MpcFinality::Aptos(AptosFinality::Committed),
        ),
    ] {
        assert_eq!(
            prover.finalities.get(&chain_kind),
            Some(&finality),
            "unexpected default finality for {chain_kind:?}"
        );
    }
    assert_eq!(prover.finalities.len(), 9);
}

#[test]
fn test_build_request_args_sets_expected_payload_hash() {
    let sign_payload = test_sign_payload();
    let ForeignTxSignPayload::V1(ref payload_v1) = sign_payload;
    let expected_hash = sign_payload.compute_msg_hash().unwrap();

    let request_args = MpcOmniProver::build_request_args(&sign_payload);

    assert_eq!(request_args.request, payload_v1.request);
    assert_eq!(
        request_args.expected_payload_hash,
        Some(expected_hash.clone())
    );

    // The MPC contract receives the request as JSON, so the hash must be serialized.
    let json = near_sdk::serde_json::to_value(&request_args).unwrap();
    assert_eq!(
        json["expected_payload_hash"],
        near_sdk::serde_json::to_value(&expected_hash).unwrap()
    );
}

fn arb_request(finality: EvmFinality) -> ForeignChainRpcRequest {
    ForeignChainRpcRequest::Arbitrum(EvmRpcRequest {
        finality,
        ..test_evm_request()
    })
}

/// The USD value equals the amount.
const PRICE_ONE_TO_ONE: u128 = 1_000_000_000_000_000_000_000_000;

fn arb_token() -> OmniAddress {
    "arb:0x0000000000000000000000000000000000000001"
        .parse()
        .unwrap()
}

fn init_transfer(origin_nonce: u64, amount: u128) -> ProverResult {
    ProverResult::InitTransfer(InitTransferMessage {
        origin_nonce,
        token: arb_token(),
        amount: U128(amount),
        recipient: "near:alice.near".parse().unwrap(),
        fee: Fee::default(),
        sender: "arb:0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap(),
        msg: String::new(),
        emitter_address: "arb:0x0000000000000000000000000000000000000004"
            .parse()
            .unwrap(),
    })
}

/// Arbitrum: `Latest` up to 100 USD, batches of 10 blocks, a window of 30 blocks.
/// `arb_token()` costs 1 USD per unit.
pub(crate) fn prover_with_fast_arb() -> MpcOmniProver {
    testing_env!(VMContextBuilder::new().build());
    let mut prover = MpcOmniProver::init("v1.signer".parse().unwrap());
    prover.set_volume_window(ChainKind::Arb, 10, 30);
    prover.set_token_prices(vec![(arb_token(), Some(U128(PRICE_ONE_TO_ONE)))]);
    prover.set_fast_finalities(
        ChainKind::Arb,
        vec![FastFinality {
            finality: MpcFinality::Evm(EvmFinality::Latest),
            usd_limit: U128(100),
        }],
    );
    prover
}

#[test]
fn test_usd_limit_for_request_secure_finality_has_no_limit() {
    let prover = prover_with_fast_arb();
    assert_eq!(
        prover.usd_limit_for_request(ChainKind::Arb, &arb_request(EvmFinality::Safe)),
        None
    );
}

#[test]
fn test_usd_limit_for_request_fast_finality_has_limit() {
    let prover = prover_with_fast_arb();
    assert_eq!(
        prover.usd_limit_for_request(ChainKind::Arb, &arb_request(EvmFinality::Latest)),
        Some(100)
    );
}

#[test]
#[should_panic(expected = "ERR_FINALITY_MISMATCH")]
fn test_usd_limit_for_request_unlisted_finality_panics() {
    let prover = prover_with_fast_arb();
    prover.usd_limit_for_request(ChainKind::Arb, &arb_request(EvmFinality::Finalized));
}

#[test]
#[should_panic(expected = "ERR_FINALITY_MISMATCH")]
fn test_usd_limit_for_request_without_fast_finalities_panics() {
    let prover = MpcOmniProver::init("v1.signer".parse().unwrap());
    prover.usd_limit_for_request(ChainKind::Arb, &arb_request(EvmFinality::Latest));
}

#[test]
#[should_panic(expected = "ERR_LIMITS_MUST_NOT_DECREASE")]
fn test_set_fast_finalities_decreasing_limits_panics() {
    let mut prover = MpcOmniProver::init("v1.signer".parse().unwrap());
    prover.set_fast_finalities(
        ChainKind::Eth,
        vec![
            FastFinality {
                finality: MpcFinality::Evm(EvmFinality::Latest),
                usd_limit: U128(200),
            },
            FastFinality {
                finality: MpcFinality::Evm(EvmFinality::Safe),
                usd_limit: U128(100),
            },
        ],
    );
}

#[test]
fn test_volume_window_chain_without_window_does_not_fit() {
    let prover = prover_with_fast_arb();
    assert!(!prover.volume_window_satisfied(ChainKind::Base, 1000, 1, 100));
}

#[test]
fn test_volume_is_counted_per_chain() {
    let mut prover = prover_with_fast_arb();
    prover.set_volume_window(ChainKind::Base, 10, 30);
    prover.bump_and_check_volume(ChainKind::Arb, 1000, 100, 100);
    assert!(!prover.volume_window_satisfied(ChainKind::Arb, 1000, 1, 100));
    assert!(prover.volume_window_satisfied(ChainKind::Base, 1000, 100, 100));
}

#[test]
fn test_get_finality_token_without_price_gets_secure_finality() {
    let prover = prover_with_fast_arb();
    let token = OmniAddress::new_zero(ChainKind::Arb).unwrap();
    assert_eq!(
        prover.get_finality(token, U128(1), 1000),
        MpcFinality::Evm(EvmFinality::Safe)
    );
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn test_set_fast_finalities_without_dao_role_panics() {
    let mut prover = MpcOmniProver::init("v1.signer".parse().unwrap());
    near_sdk::testing_env!(near_sdk::test_utils::VMContextBuilder::new()
        .predecessor_account_id("stranger.near".parse().unwrap())
        .build());
    prover.set_fast_finalities(ChainKind::Arb, vec![]);
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn test_set_volume_window_without_dao_role_panics() {
    let mut prover = MpcOmniProver::init("v1.signer".parse().unwrap());
    near_sdk::testing_env!(near_sdk::test_utils::VMContextBuilder::new()
        .predecessor_account_id("stranger.near".parse().unwrap())
        .build());
    prover.set_volume_window(ChainKind::Arb, 10, 30);
}

#[test]
fn test_count_fast_transfer_counts_a_transfer_once() {
    let mut prover = prover_with_fast_arb();
    prover
        .count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(1, 100), 100)
        .unwrap();
    // A retry of the same transfer is not counted again.
    prover
        .count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(1, 100), 100)
        .unwrap();
    assert!(!prover.volume_window_satisfied(ChainKind::Arb, 1000, 1, 100));
}

#[test]
#[should_panic(expected = "Volume limit exceeded for the batch window")]
fn test_count_fast_transfer_over_the_limit_panics() {
    let mut prover = prover_with_fast_arb();
    prover
        .count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(1, 100), 100)
        .unwrap();
    let _ = prover.count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(2, 1), 100);
}

#[test]
fn test_count_fast_transfer_token_without_price_fails() {
    let mut prover = prover_with_fast_arb();
    prover.set_token_prices(vec![(arb_token(), None)]);
    assert_eq!(
        prover.count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(1, 1), 100),
        Err("ERR_TOKEN_HAS_NO_PRICE".to_string())
    );
}

#[test]
fn test_get_finality_picks_fast_finality_within_the_limit() {
    let mut prover = prover_with_fast_arb();
    assert_eq!(
        prover.get_finality(arb_token(), U128(100), 1000),
        MpcFinality::Evm(EvmFinality::Latest)
    );
    prover
        .count_fast_transfer(ChainKind::Arb, 1000, &init_transfer(1, 50), 100)
        .unwrap();
    assert_eq!(
        prover.get_finality(arb_token(), U128(51), 1000),
        MpcFinality::Evm(EvmFinality::Safe)
    );
}

#[test]
fn test_set_token_prices_sets_and_removes_many_at_once() {
    let mut prover = prover_with_fast_arb();
    let other_token: OmniAddress = "arb:0x0000000000000000000000000000000000000002"
        .parse()
        .unwrap();
    prover.set_token_prices(vec![
        (arb_token(), None),
        (other_token.clone(), Some(U128(5))),
    ]);
    assert_eq!(prover.get_token_price(arb_token()), None);
    assert_eq!(prover.get_token_price(other_token), Some(U128(5)));
}

#[test]
fn test_set_token_prices_by_price_operator() {
    let mut prover = prover_with_fast_arb();
    let operator: near_sdk::AccountId = "operator.near".parse().unwrap();
    prover.acl_grant_role(Role::PriceOperator.into(), operator.clone());
    testing_env!(VMContextBuilder::new()
        .predecessor_account_id(operator)
        .build());
    prover.set_token_prices(vec![(arb_token(), Some(U128(5)))]);
    assert_eq!(prover.get_token_price(arb_token()), Some(U128(5)));
}

#[test]
#[should_panic(expected = "Insufficient permissions")]
fn test_set_token_prices_without_role_panics() {
    let mut prover = prover_with_fast_arb();
    testing_env!(VMContextBuilder::new()
        .predecessor_account_id("stranger.near".parse().unwrap())
        .build());
    prover.set_token_prices(vec![(arb_token(), Some(U128(5)))]);
}

#[test]
fn test_usd_value_for_tokens_with_different_decimals() {
    // USDC, 6 decimals, $1: price = 10^-6 * 10^30.
    assert_eq!(usd_value(1_000_000, 10u128.pow(24)), 1_000_000);
    // ETH, 18 decimals, $3000: price = 3 * 10^-15 * 10^30.
    assert_eq!(usd_value(10u128.pow(18), 3 * 10u128.pow(15)), 3_000_000_000);
    // NEAR, 24 decimals, $3: price = 3 * 10^-24 * 10^30.
    assert_eq!(usd_value(10u128.pow(24), 3_000_000), 3_000_000);
}

#[test]
fn test_usd_value_rounds_up() {
    assert_eq!(usd_value(1, 1), 1);
}

#[test]
fn test_usd_value_saturates_on_overflow() {
    assert_eq!(usd_value(u128::MAX, 2), u128::MAX);
}

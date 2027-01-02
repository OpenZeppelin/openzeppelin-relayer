//! XDR utility functions for Stellar transaction processing.
//!
//! This module provides utilities for parsing, validating, and manipulating
//! Stellar transaction XDR (External Data Representation) structures. It includes
//! support for regular transactions, fee-bump transactions, and various transaction
//! formats (V0, V1).

use crate::models::StellarValidationError;
use eyre::{eyre, Result};
use stellar_strkey::ed25519::{MuxedAccount as StrkeyMuxedAccount, PublicKey};
use stellar_xdr::{
    DecoratedSignature, FeeBumpTransaction, FeeBumpTransactionEnvelope, FeeBumpTransactionInnerTx,
    Limits, MuxedAccount, Operation, OperationBody, ReadXdr, TransactionEnvelope, TransactionExt,
    TransactionV1Envelope, Uint256, VecM, WriteXdr,
};

/// Parse a transaction XDR string into a TransactionEnvelope
pub fn parse_transaction_xdr(xdr: &str, expect_signed: bool) -> Result<TransactionEnvelope> {
    let envelope = TransactionEnvelope::from_xdr_base64(xdr, Limits::none())
        .map_err(|e| StellarValidationError::InvalidXdr(e.to_string()))?;

    if expect_signed && !is_signed(&envelope) {
        return Err(StellarValidationError::UnexpectedUnsignedXdr.into());
    }

    Ok(envelope)
}

/// Check if a transaction envelope is signed
pub fn is_signed(envelope: &TransactionEnvelope) -> bool {
    match envelope {
        TransactionEnvelope::TxV0(e) => !e.signatures.is_empty(),
        TransactionEnvelope::Tx(TransactionV1Envelope { signatures, .. }) => !signatures.is_empty(),
        TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope { signatures, .. }) => {
            !signatures.is_empty()
        }
    }
}

/// Check if a transaction envelope is a fee-bump transaction
pub fn is_fee_bump(envelope: &TransactionEnvelope) -> bool {
    matches!(envelope, TransactionEnvelope::TxFeeBump(_))
}

/// Extract the source account from a transaction envelope
pub fn extract_source_account(envelope: &TransactionEnvelope) -> Result<String> {
    let muxed_account = match envelope {
        TransactionEnvelope::TxV0(e) => {
            // For V0 transactions, the source account is Ed25519 only
            let bytes: [u8; 32] = e.tx.source_account_ed25519.0;
            let pk = PublicKey(bytes);
            return Ok(format!("{pk}"));
        }
        TransactionEnvelope::Tx(TransactionV1Envelope { tx, .. }) => &tx.source_account,
        TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope { tx, .. }) => &tx.fee_source,
    };

    muxed_account_to_string(muxed_account)
}

/// Extract the inner transaction's underlying Ed25519 source account (`G...`) and sequence number.
///
/// For fee-bump envelopes, this inspects the wrapped inner transaction rather than the outer
/// `fee_source`, and resolves muxed inner accounts (`M...`) to their underlying `G...` address.
pub fn extract_inner_source_and_sequence(envelope: &TransactionEnvelope) -> Result<(String, i64)> {
    match envelope {
        TransactionEnvelope::TxV0(e) => {
            let pk = PublicKey(e.tx.source_account_ed25519.0);
            Ok((format!("{pk}"), e.tx.seq_num.0))
        }
        TransactionEnvelope::Tx(TransactionV1Envelope { tx, .. }) => {
            Ok((muxed_account_to_string(&tx.source_account)?, tx.seq_num.0))
        }
        TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope { tx, .. }) => {
            let FeeBumpTransactionInnerTx::Tx(inner) = &tx.inner_tx;
            Ok((
                muxed_account_to_string(&inner.tx.source_account)?,
                inner.tx.seq_num.0,
            ))
        }
    }
}

/// Validate that the source account of a transaction matches the expected account
pub fn validate_source_account(envelope: &TransactionEnvelope, expected: &str) -> Result<()> {
    let source = extract_source_account(envelope)?;
    if source != expected {
        return Err(eyre!(
            "Source account mismatch: expected {}, got {}",
            expected,
            source
        ));
    }
    Ok(())
}

/// Build a fee-bump transaction envelope.
///
/// Per Stellar CAP-0015, `fee_source` may match the inner transaction's source account
/// (for example, wrapping a pre-signed multi-party transaction where the relayer is also
/// the inner source). Policies that forbid self-sourced inner transactions (such as
/// `StellarFeePaymentStrategy::User` gasless mode) enforce that restriction separately
/// in `StellarTransactionValidator::validate_source_account_not_relayer`.
pub fn build_fee_bump_envelope(
    inner_envelope: TransactionEnvelope,
    fee_source: &str,
    max_fee: i64,
) -> Result<TransactionEnvelope> {
    // Validate that the inner transaction is signed
    if !is_signed(&inner_envelope) {
        return Err(eyre!("Inner transaction must be signed before fee-bumping"));
    }

    // Convert fee source to MuxedAccount
    let fee_source_muxed = string_to_muxed_account(fee_source)?;

    // Create the inner transaction wrapper
    let inner_tx = match inner_envelope {
        TransactionEnvelope::TxV0(v0_envelope) => {
            // Convert V0 to V1 envelope for fee-bump
            FeeBumpTransactionInnerTx::Tx(convert_v0_to_v1_envelope(v0_envelope))
        }
        TransactionEnvelope::Tx(e) => FeeBumpTransactionInnerTx::Tx(e),
        TransactionEnvelope::TxFeeBump(_) => {
            return Err(eyre!("Cannot fee-bump a fee-bump transaction"));
        }
    };

    // Create the fee-bump transaction
    let fee_bump_tx = FeeBumpTransaction {
        fee_source: fee_source_muxed,
        fee: max_fee,
        inner_tx,
        ext: stellar_xdr::FeeBumpTransactionExt::V0,
    };

    // Create the fee-bump envelope (unsigned initially)
    let fee_bump_envelope = FeeBumpTransactionEnvelope {
        tx: fee_bump_tx,
        signatures: vec![].try_into()?,
    };

    Ok(TransactionEnvelope::TxFeeBump(fee_bump_envelope))
}

/// Extract the inner transaction hash from a fee-bump envelope
pub fn extract_inner_transaction_hash(envelope: &TransactionEnvelope) -> Result<String> {
    match envelope {
        TransactionEnvelope::TxFeeBump(fb_envelope) => {
            let FeeBumpTransactionInnerTx::Tx(inner_tx) = &fb_envelope.tx.inner_tx;

            // Calculate the hash of the inner transaction
            let inner_envelope = TransactionEnvelope::Tx(inner_tx.clone());
            let hash = calculate_transaction_hash(&inner_envelope)?;
            Ok(hash)
        }
        _ => Err(eyre!("Not a fee-bump transaction")),
    }
}

/// Calculate the hash of a transaction envelope
pub fn calculate_transaction_hash(envelope: &TransactionEnvelope) -> Result<String> {
    use sha2::{Digest, Sha256};

    let xdr_bytes = envelope
        .to_xdr(Limits::none())
        .map_err(|e| eyre!("Failed to serialize transaction: {}", e))?;

    let mut hasher = Sha256::new();
    hasher.update(&xdr_bytes);
    let hash = hasher.finalize();

    Ok(hex::encode(hash))
}

/// Convert a MuxedAccount to a string representation
pub fn muxed_account_to_string(muxed: &MuxedAccount) -> Result<String> {
    match muxed {
        MuxedAccount::Ed25519(key) => {
            let bytes: [u8; 32] = key.0;
            let pk = PublicKey(bytes);
            Ok(format!("{pk}"))
        }
        MuxedAccount::MuxedEd25519(m) => {
            // For muxed accounts, we need to extract the underlying ed25519 key
            let bytes: [u8; 32] = m.ed25519.0;
            let pk = PublicKey(bytes);
            Ok(format!("{pk}"))
        }
    }
}

/// Convert a string address to a MuxedAccount
/// Supports both Ed25519 (G...) and MuxedEd25519 (M...) account formats
pub fn string_to_muxed_account(address: &str) -> Result<MuxedAccount> {
    // Try to parse as muxed account first (M... format)
    if let Ok(muxed) = StrkeyMuxedAccount::from_string(address) {
        return Ok(MuxedAccount::MuxedEd25519(
            stellar_xdr::MuxedAccountMed25519 {
                id: muxed.id,
                ed25519: Uint256(muxed.ed25519),
            },
        ));
    }

    // Fall back to Ed25519 (G... format)
    let pk =
        PublicKey::from_string(address).map_err(|e| eyre!("Failed to decode account ID: {}", e))?;

    let key = Uint256(pk.0);
    Ok(MuxedAccount::Ed25519(key))
}

/// Extract operations from a transaction envelope
pub fn extract_operations(envelope: &TransactionEnvelope) -> Result<&VecM<Operation, 100>> {
    match envelope {
        TransactionEnvelope::TxV0(e) => Ok(&e.tx.operations),
        TransactionEnvelope::Tx(e) => Ok(&e.tx.operations),
        TransactionEnvelope::TxFeeBump(e) => {
            // For fee-bump transactions, extract operations from inner transaction
            match &e.tx.inner_tx {
                FeeBumpTransactionInnerTx::Tx(inner) => Ok(&inner.tx.operations),
            }
        }
    }
}

/// Check if a transaction envelope contains operations that require simulation
pub fn xdr_needs_simulation(envelope: &TransactionEnvelope) -> Result<bool> {
    let operations = extract_operations(envelope)?;

    // Check if any operation is a Soroban operation
    for op in operations.iter() {
        if matches!(op.body, OperationBody::InvokeHostFunction(_)) {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Extract the resource fee from a transaction's SorobanTransactionData if present.
///
/// Returns Some(resource_fee) if the transaction has TransactionExt::V1 with resourceFee > 0.
/// Returns None if TransactionExt::V0 or resourceFee is 0 or the transaction is V0 format.
pub fn extract_soroban_resource_fee(envelope: &TransactionEnvelope) -> Option<i64> {
    let ext = match envelope {
        TransactionEnvelope::TxV0(_) => return None, // V0 doesn't support Soroban
        TransactionEnvelope::Tx(e) => &e.tx.ext,
        TransactionEnvelope::TxFeeBump(fb) => {
            let FeeBumpTransactionInnerTx::Tx(inner) = &fb.tx.inner_tx;
            &inner.tx.ext
        }
    };

    match ext {
        TransactionExt::V1(soroban_data) => {
            let fee = soroban_data.resource_fee;
            if fee > 0 {
                Some(fee)
            } else {
                None
            }
        }
        TransactionExt::V0 => None,
    }
}

/// Attach signatures to a transaction envelope
/// This function handles all envelope types (V0, V1, and FeeBump)
pub fn attach_signatures_to_envelope(
    envelope: &mut TransactionEnvelope,
    signatures: Vec<DecoratedSignature>,
) -> Result<()> {
    let signatures_vec: VecM<DecoratedSignature, 20> = signatures
        .try_into()
        .map_err(|_| eyre!("Too many signatures (max 20)"))?;

    match envelope {
        TransactionEnvelope::TxV0(ref mut v0_env) => {
            v0_env.signatures = signatures_vec;
        }
        TransactionEnvelope::Tx(ref mut v1_env) => {
            v1_env.signatures = signatures_vec;
        }
        TransactionEnvelope::TxFeeBump(ref mut fb_env) => {
            fb_env.signatures = signatures_vec;
        }
    }

    Ok(())
}

/// Convert a V0 transaction envelope to V1 format
/// This is required for fee-bump transactions as they only support V1 inner transactions
fn convert_v0_to_v1_envelope(
    v0_envelope: stellar_xdr::TransactionV0Envelope,
) -> TransactionV1Envelope {
    let v0_tx = &v0_envelope.tx;
    let source_bytes: [u8; 32] = v0_tx.source_account_ed25519.0;

    // Create V1 transaction from V0 data
    let tx = stellar_xdr::Transaction {
        source_account: MuxedAccount::Ed25519(Uint256(source_bytes)),
        fee: v0_tx.fee,
        seq_num: v0_tx.seq_num.clone(),
        cond: match v0_tx.time_bounds.clone() {
            Some(tb) => stellar_xdr::Preconditions::Time(tb),
            None => stellar_xdr::Preconditions::None,
        },
        memo: v0_tx.memo.clone(),
        operations: v0_tx.operations.clone(),
        ext: stellar_xdr::TransactionExt::V0,
    };

    // Create V1 envelope with V0 signatures
    TransactionV1Envelope {
        tx,
        signatures: v0_envelope.signatures.clone(),
    }
}

/// Update the sequence number in an XDR envelope
pub fn update_xdr_sequence(envelope: &mut TransactionEnvelope, sequence: i64) -> Result<()> {
    match envelope {
        TransactionEnvelope::TxV0(ref mut e) => {
            e.tx.seq_num = stellar_xdr::SequenceNumber(sequence);
        }
        TransactionEnvelope::Tx(ref mut e) => {
            e.tx.seq_num = stellar_xdr::SequenceNumber(sequence);
        }
        TransactionEnvelope::TxFeeBump(_) => {
            return Err(eyre!("Cannot set sequence number on fee-bump transaction"));
        }
    }
    Ok(())
}

/// Update the fee in an XDR envelope
pub fn update_xdr_fee(envelope: &mut TransactionEnvelope, fee: u32) -> Result<()> {
    match envelope {
        TransactionEnvelope::TxV0(ref mut e) => {
            e.tx.fee = fee;
        }
        TransactionEnvelope::Tx(ref mut e) => {
            e.tx.fee = fee;
        }
        TransactionEnvelope::TxFeeBump(_) => {
            return Err(eyre!(
                "Cannot set fee on fee-bump transaction - use max_fee instead"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::transaction::stellar::test_helpers::*;
    use stellar_strkey::ed25519::PublicKey;
    use stellar_xdr::{
        Asset, FeeBumpTransactionInnerTx, HostFunction, InvokeContractArgs, InvokeHostFunctionOp,
        Limits, Memo, MuxedAccount, Operation, OperationBody, PaymentOp, Preconditions,
        SequenceNumber, Signature, SignatureHint, TransactionV0, TransactionV0Envelope, Uint256,
        VecM,
    };

    // Helper to get test XDR
    fn get_unsigned_xdr() -> String {
        create_unsigned_xdr(TEST_PK, TEST_PK_2)
    }

    fn get_signed_xdr() -> String {
        create_signed_xdr(TEST_PK, TEST_PK_2)
    }

    #[test]
    fn test_parse_unsigned_xdr() {
        // This test should parse an unsigned transaction XDR successfully
        let unsigned_xdr = get_unsigned_xdr();
        let result = parse_transaction_xdr(&unsigned_xdr, false);
        assert!(result.is_ok(), "Failed to parse unsigned XDR");

        let envelope = result.unwrap();
        assert!(
            !is_signed(&envelope),
            "Unsigned XDR should not have signatures"
        );
    }

    #[test]
    fn test_parse_signed_xdr() {
        // This test should parse a signed transaction XDR successfully
        let signed_xdr = get_signed_xdr();
        let result = parse_transaction_xdr(&signed_xdr, true);
        assert!(result.is_ok(), "Failed to parse signed XDR");

        let envelope = result.unwrap();
        assert!(is_signed(&envelope), "Signed XDR should have signatures");
    }

    #[test]
    fn test_parse_invalid_xdr() {
        // This test should fail when parsing invalid XDR
        let result = parse_transaction_xdr(INVALID_XDR, false);
        assert!(result.is_err(), "Should fail to parse invalid XDR");
    }

    #[test]
    fn test_validate_unsigned_xdr_expecting_signed() {
        // This test should fail when unsigned XDR is provided but signed is expected
        let unsigned_xdr = get_unsigned_xdr();
        let result = parse_transaction_xdr(&unsigned_xdr, true);
        assert!(
            result.is_err(),
            "Should fail when expecting signed but got unsigned"
        );
    }

    #[test]
    fn test_extract_source_account_from_xdr() {
        // This test should extract the source account from the transaction
        let unsigned_xdr = get_unsigned_xdr();
        let envelope = parse_transaction_xdr(&unsigned_xdr, false).unwrap();
        let source_account = extract_source_account(&envelope).unwrap();
        assert!(!source_account.is_empty(), "Should extract source account");
        assert_eq!(source_account, TEST_PK);
    }

    #[test]
    fn test_validate_source_account() {
        // This test should validate that the source account matches expected
        let unsigned_xdr = get_unsigned_xdr();
        let envelope = parse_transaction_xdr(&unsigned_xdr, false).unwrap();
        let source_account = extract_source_account(&envelope).unwrap();

        // This should pass
        let result = validate_source_account(&envelope, &source_account);
        assert!(result.is_ok(), "Should validate matching source account");

        // This should fail
        let result = validate_source_account(&envelope, "DIFFERENT_ACCOUNT");
        assert!(
            result.is_err(),
            "Should fail with non-matching source account"
        );
    }

    #[test]
    fn test_build_fee_bump_envelope() {
        // This test should create a fee-bump transaction from a signed inner transaction
        let signed_xdr = get_signed_xdr();
        let inner_envelope = parse_transaction_xdr(&signed_xdr, true).unwrap();
        let max_fee = 10_000_000; // 1 XLM

        let result = build_fee_bump_envelope(inner_envelope, TEST_PK_2, max_fee);
        assert!(result.is_ok(), "Should build fee-bump envelope");

        let fee_bump_envelope = result.unwrap();
        assert!(
            is_fee_bump(&fee_bump_envelope),
            "Should be a fee-bump transaction"
        );
    }

    #[test]
    fn test_build_fee_bump_envelope_allows_same_source_as_inner() {
        // Per CAP-0015, fee_source may equal the inner transaction source (e.g., co-signed
        // multi-party transaction where the relayer is also the inner source).
        let mut inner_envelope = create_simple_v1_envelope(TEST_PK, TEST_PK_2);
        let sig_user = dummy_signature_with_hint([0x11, 0x22, 0x33, 0x44]);
        let sig_relayer = dummy_signature_with_hint([0x55, 0x66, 0x77, 0x88]);
        add_signatures_to_envelope(
            &mut inner_envelope,
            vec![sig_user.clone(), sig_relayer.clone()],
        );
        let inner_source = extract_source_account(&inner_envelope).unwrap();
        let max_fee = 10_000_000;

        let fee_bump_envelope = build_fee_bump_envelope(inner_envelope, &inner_source, max_fee)
            .expect("CAP-0015 allows fee-bump source equal to inner transaction source");
        assert!(is_fee_bump(&fee_bump_envelope));

        match fee_bump_envelope {
            TransactionEnvelope::TxFeeBump(fb) => {
                assert_eq!(
                    muxed_account_to_string(&fb.tx.fee_source).unwrap(),
                    inner_source
                );
                assert_eq!(fb.tx.fee, max_fee);
                assert!(fb.signatures.is_empty());

                let FeeBumpTransactionInnerTx::Tx(inner) = fb.tx.inner_tx;
                assert_eq!(
                    muxed_account_to_string(&inner.tx.source_account).unwrap(),
                    inner_source
                );
                assert_eq!(inner.signatures.as_slice(), &[sig_user, sig_relayer]);
            }
            other => panic!("Expected TxFeeBump envelope, got {other:?}"),
        }
    }

    #[test]
    fn test_build_fee_bump_envelope_same_source_v0_preserves_signatures() {
        let mut v0_envelope = create_simple_v0_envelope(TEST_PK, TEST_PK_2);
        let sig1 = dummy_signature_with_hint([0x01, 0x02, 0x03, 0x04]);
        let sig2 = dummy_signature_with_hint([0x05, 0x06, 0x07, 0x08]);
        add_signatures_to_envelope(&mut v0_envelope, vec![sig1.clone(), sig2.clone()]);

        let fee_bump_envelope = build_fee_bump_envelope(v0_envelope, TEST_PK, 5_000_000)
            .expect("V0 inner tx with same source should upgrade cleanly into fee-bump");

        match fee_bump_envelope {
            TransactionEnvelope::TxFeeBump(fb) => {
                assert_eq!(muxed_account_to_string(&fb.tx.fee_source).unwrap(), TEST_PK);
                let FeeBumpTransactionInnerTx::Tx(inner) = fb.tx.inner_tx;
                assert_eq!(
                    muxed_account_to_string(&inner.tx.source_account).unwrap(),
                    TEST_PK
                );
                assert_eq!(inner.signatures.as_slice(), &[sig1, sig2]);
            }
            other => panic!("Expected TxFeeBump envelope, got {other:?}"),
        }
    }

    #[test]
    fn test_build_fee_bump_envelope_same_source_rejects_unsigned_inner() {
        let unsigned_inner = create_simple_v1_envelope(TEST_PK, TEST_PK_2);
        let err = build_fee_bump_envelope(unsigned_inner, TEST_PK, 10_000_000)
            .expect_err("Unsigned inner transaction must be rejected");
        assert!(
            err.to_string().contains("Inner transaction must be signed"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_build_fee_bump_envelope_rejects_nested_fee_bump() {
        let inner = create_signed_v1_envelope(TEST_PK, TEST_PK_2);
        let mut outer = build_fee_bump_envelope(inner, TEST_PK, 10_000_000).unwrap();
        attach_signatures_to_envelope(&mut outer, vec![dummy_signature()]).unwrap();

        let err = build_fee_bump_envelope(outer, TEST_PK, 20_000_000)
            .expect_err("Nested fee-bump must be rejected");
        assert!(
            err.to_string()
                .contains("Cannot fee-bump a fee-bump transaction"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_extract_inner_source_and_sequence_all_envelope_types() {
        // V1 envelope
        let mut v1 = create_signed_v1_envelope(TEST_PK, TEST_PK_2);
        update_xdr_sequence(&mut v1, 42).unwrap();
        assert_eq!(
            extract_inner_source_and_sequence(&v1).unwrap(),
            (TEST_PK.to_string(), 42)
        );

        // Fee-bump wrapping distinct inner source -> returns inner source & sequence, not fee_source
        let fb_distinct = build_fee_bump_envelope(v1.clone(), TEST_PK_2, 10_000_000).unwrap();
        assert_eq!(
            extract_inner_source_and_sequence(&fb_distinct).unwrap(),
            (TEST_PK.to_string(), 42)
        );

        // Fee-bump wrapping muxed inner source -> resolves muxed M... to underlying G...
        let pk = PublicKey::from_string(TEST_PK).unwrap();
        let muxed_addr = StrkeyMuxedAccount {
            ed25519: pk.0,
            id: 99,
        }
        .to_string();
        let mut muxed_v1 = create_signed_v1_envelope(TEST_PK, TEST_PK_2);
        if let TransactionEnvelope::Tx(ref mut env) = muxed_v1 {
            env.tx.source_account = string_to_muxed_account(&muxed_addr).unwrap();
            env.tx.seq_num = SequenceNumber(77);
        }
        let fb_muxed = build_fee_bump_envelope(muxed_v1, TEST_PK, 10_000_000).unwrap();
        assert_eq!(
            extract_inner_source_and_sequence(&fb_muxed).unwrap(),
            (TEST_PK.to_string(), 77)
        );

        // V0 envelope
        let v0 = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: TransactionV0 {
                source_account_ed25519: Uint256(pk.0),
                fee: 100,
                seq_num: SequenceNumber(123),
                time_bounds: None,
                memo: Memo::None,
                operations: VecM::default(),
                ext: stellar_xdr::TransactionV0Ext::V0,
            },
            signatures: VecM::default(),
        });
        assert_eq!(
            extract_inner_source_and_sequence(&v0).unwrap(),
            (TEST_PK.to_string(), 123)
        );
    }

    #[test]
    fn test_extract_inner_transaction_hash() {
        // This test should extract the hash of the inner transaction from a fee-bump
        let signed_xdr = get_signed_xdr();
        let inner_envelope = parse_transaction_xdr(&signed_xdr, true).unwrap();
        let fee_bump_envelope =
            build_fee_bump_envelope(inner_envelope.clone(), TEST_PK_2, 10_000_000).unwrap();

        let inner_hash = extract_inner_transaction_hash(&fee_bump_envelope).unwrap();
        assert!(
            !inner_hash.is_empty(),
            "Should extract inner transaction hash"
        );
    }

    #[test]
    fn test_extract_operations_from_v1_envelope() {
        // Test extracting operations from a V1 envelope
        let envelope_xdr = get_unsigned_xdr();
        let parsed = TransactionEnvelope::from_xdr_base64(envelope_xdr, Limits::none()).unwrap();

        let operations = extract_operations(&parsed).unwrap();
        assert_eq!(operations.len(), 1, "Should extract 1 operation");

        // Verify the operation details
        if let OperationBody::Payment(payment) = &operations[0].body {
            assert_eq!(payment.amount, 1000000, "Payment amount should be 0.1 XLM");
        } else {
            panic!("Expected payment operation");
        }
    }

    #[test]
    fn test_extract_operations_from_v0_envelope() {
        // Test extracting operations from a V0 envelope
        let payment_op = create_native_payment_operation(TEST_PK_2, 2000000);
        let envelope = create_v0_envelope(TEST_PK, vec![payment_op], 100, 1);

        let operations = extract_operations(&envelope).unwrap();
        assert_eq!(operations.len(), 1, "Should extract 1 operation from V0");

        if let OperationBody::Payment(payment) = &operations[0].body {
            assert_eq!(payment.amount, 2000000, "Payment amount should be 0.2 XLM");
        } else {
            panic!("Expected payment operation");
        }
    }

    #[test]
    fn test_extract_operations_from_fee_bump() {
        // Test extracting operations from a fee-bump envelope
        let signed_xdr = get_signed_xdr();
        let inner_envelope = parse_transaction_xdr(&signed_xdr, true).unwrap();
        let fee_bump_envelope =
            build_fee_bump_envelope(inner_envelope, TEST_PK_2, 10_000_000).unwrap();

        let operations = extract_operations(&fee_bump_envelope).unwrap();
        assert_eq!(
            operations.len(),
            1,
            "Should extract operations from inner tx"
        );

        if let OperationBody::Payment(payment) = &operations[0].body {
            assert_eq!(payment.amount, 1000000, "Payment amount should be 0.1 XLM");
        } else {
            panic!("Expected payment operation");
        }
    }

    #[test]
    fn test_xdr_needs_simulation_with_soroban_operation() {
        // Test that Soroban operations require simulation
        let invoke_op = InvokeHostFunctionOp {
            host_function: HostFunction::InvokeContract(InvokeContractArgs {
                contract_address: stellar_xdr::ScAddress::Contract(stellar_xdr::ContractId(
                    stellar_xdr::Hash([0u8; 32]),
                )),
                function_name: "test".try_into().unwrap(),
                args: vec![].try_into().unwrap(),
            }),
            auth: vec![].try_into().unwrap(),
        };

        let operation = Operation {
            source_account: None,
            body: OperationBody::InvokeHostFunction(invoke_op),
        };

        let envelope = create_v1_envelope(TEST_PK, vec![operation], 100, 1);

        let needs_sim = xdr_needs_simulation(&envelope).unwrap();
        assert!(needs_sim, "Soroban operations should require simulation");
    }

    #[test]
    fn test_xdr_needs_simulation_without_soroban() {
        // Test that non-Soroban operations don't require simulation
        let envelope_xdr = get_unsigned_xdr();
        let parsed = TransactionEnvelope::from_xdr_base64(envelope_xdr, Limits::none()).unwrap();

        let needs_sim = xdr_needs_simulation(&parsed).unwrap();
        assert!(
            !needs_sim,
            "Payment operations should not require simulation"
        );
    }

    #[test]
    fn test_xdr_needs_simulation_with_multiple_operations() {
        // Test with multiple operations where at least one is Soroban
        let payment_op = create_native_payment_operation(TEST_PK_2, 1000000);

        // Create a Soroban operation
        let soroban_op = Operation {
            source_account: None,
            body: OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
                host_function: HostFunction::InvokeContract(InvokeContractArgs {
                    contract_address: stellar_xdr::ScAddress::Contract(stellar_xdr::ContractId(
                        stellar_xdr::Hash([0u8; 32]),
                    )),
                    function_name: "test".try_into().unwrap(),
                    args: vec![].try_into().unwrap(),
                }),
                auth: vec![].try_into().unwrap(),
            }),
        };

        let envelope = create_v1_envelope(TEST_PK, vec![payment_op, soroban_op], 100, 1);

        let needs_sim = xdr_needs_simulation(&envelope).unwrap();
        assert!(
            needs_sim,
            "Should require simulation when any operation is Soroban"
        );
    }

    #[test]
    fn test_calculate_transaction_hash() {
        // Test transaction hash calculation
        let envelope_xdr = get_signed_xdr();
        let envelope = parse_transaction_xdr(&envelope_xdr, true).unwrap();

        let hash1 = calculate_transaction_hash(&envelope).unwrap();
        let hash2 = calculate_transaction_hash(&envelope).unwrap();

        // Hash should be deterministic
        assert_eq!(hash1, hash2, "Hash should be deterministic");
        assert_eq!(hash1.len(), 64, "SHA256 hash should be 64 hex characters");

        // Verify it's valid hex
        assert!(
            hash1.chars().all(|c| c.is_ascii_hexdigit()),
            "Hash should be valid hex"
        );
    }

    #[test]
    fn test_muxed_account_conversion() {
        let address = "GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ";
        let muxed = string_to_muxed_account(address).unwrap();
        let back = muxed_account_to_string(&muxed).unwrap();
        assert_eq!(address, back);
    }

    #[test]
    fn test_muxed_account_ed25519_variant() {
        // Test handling of regular Ed25519 accounts
        let muxed = string_to_muxed_account(TEST_PK).unwrap();

        match muxed {
            MuxedAccount::Ed25519(_) => (),
            _ => panic!("Expected Ed25519 variant"),
        }

        let back = muxed_account_to_string(&muxed).unwrap();
        assert_eq!(TEST_PK, back);
    }

    #[test]
    fn test_muxed_account_muxed_ed25519_variant() {
        // Test handling of MuxedEd25519 accounts
        let pk = parse_public_key(TEST_PK);

        let muxed = MuxedAccount::MuxedEd25519(stellar_xdr::MuxedAccountMed25519 {
            id: 123456789,
            ed25519: Uint256(pk.0),
        });

        let address = muxed_account_to_string(&muxed).unwrap();
        assert_eq!(address, TEST_PK);
    }

    #[test]
    fn test_v0_to_v1_conversion_in_fee_bump() {
        // Test the V0 to V1 conversion logic in build_fee_bump_envelope
        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Create V0 transaction with time bounds
        let time_bounds = stellar_xdr::TimeBounds {
            min_time: stellar_xdr::TimePoint(1000),
            max_time: stellar_xdr::TimePoint(2000),
        };

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: Asset::Native,
                amount: 3000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 200,
            seq_num: SequenceNumber(42),
            time_bounds: Some(time_bounds.clone()),
            memo: Memo::Text("Test memo".as_bytes().to_vec().try_into().unwrap()),
            operations: operations.clone(),
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        // Add a signature to V0 envelope
        let sig = DecoratedSignature {
            hint: SignatureHint([1, 2, 3, 4]),
            signature: Signature(vec![5u8; 64].try_into().unwrap()),
        };

        let v0_envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![sig.clone()].try_into().unwrap(),
        });

        // Build fee-bump from V0 envelope
        let fee_source = "GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ";
        let fee_bump_envelope =
            build_fee_bump_envelope(v0_envelope, fee_source, 50_000_000).unwrap();

        // Verify it's a fee-bump envelope
        assert!(matches!(
            fee_bump_envelope,
            TransactionEnvelope::TxFeeBump(_)
        ));

        if let TransactionEnvelope::TxFeeBump(fb_env) = fee_bump_envelope {
            // Verify fee source
            let fb_source = muxed_account_to_string(&fb_env.tx.fee_source).unwrap();
            assert_eq!(fb_source, fee_source);
            assert_eq!(fb_env.tx.fee, 50_000_000);

            // Verify inner transaction was properly converted
            let FeeBumpTransactionInnerTx::Tx(inner_v1) = &fb_env.tx.inner_tx;
            // Check that V0 data was preserved in V1 format
            assert_eq!(inner_v1.tx.fee, 200);
            assert_eq!(inner_v1.tx.seq_num.0, 42);

            // Check time bounds conversion
            if let Preconditions::Time(tb) = &inner_v1.tx.cond {
                assert_eq!(tb.min_time.0, 1000);
                assert_eq!(tb.max_time.0, 2000);
            } else {
                panic!("Expected time bounds in preconditions");
            }

            // Check memo preservation
            if let Memo::Text(text) = &inner_v1.tx.memo {
                assert_eq!(text.as_slice(), "Test memo".as_bytes());
            } else {
                panic!("Expected text memo");
            }

            // Check operations preservation
            assert_eq!(inner_v1.tx.operations.len(), 1);
            // Check signatures were preserved
            assert_eq!(inner_v1.signatures.len(), 1);
            assert_eq!(inner_v1.signatures[0].hint, sig.hint);
        }
    }

    #[test]
    fn test_attach_signatures_to_envelope() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            DecoratedSignature, Memo, Operation, OperationBody, PaymentOp, SequenceNumber,
            Signature, SignatureHint, TransactionV0, TransactionV0Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Create a test transaction
        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let mut envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![].try_into().unwrap(),
        });

        // Create test signatures
        let sig1 = DecoratedSignature {
            hint: SignatureHint([1, 2, 3, 4]),
            signature: Signature(vec![1u8; 64].try_into().unwrap()),
        };
        let sig2 = DecoratedSignature {
            hint: SignatureHint([5, 6, 7, 8]),
            signature: Signature(vec![2u8; 64].try_into().unwrap()),
        };

        // Attach signatures
        let result = attach_signatures_to_envelope(&mut envelope, vec![sig1, sig2]);
        assert!(result.is_ok());

        // Verify signatures were attached
        match &envelope {
            TransactionEnvelope::TxV0(e) => {
                assert_eq!(e.signatures.len(), 2);
                assert_eq!(e.signatures[0].hint.0, [1, 2, 3, 4]);
                assert_eq!(e.signatures[1].hint.0, [5, 6, 7, 8]);
            }
            _ => panic!("Expected V0 envelope"),
        }
    }

    #[test]
    fn test_extract_operations() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction, TransactionV0,
            TransactionV0Envelope, TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Create test operation
        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op.clone()].try_into().unwrap();

        // Test V0 envelope
        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: None,
            memo: Memo::None,
            operations: operations.clone(),
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let v0_envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![].try_into().unwrap(),
        });

        let extracted_ops = extract_operations(&v0_envelope).unwrap();
        assert_eq!(extracted_ops.len(), 1);

        // Test V1 envelope
        let tx_v1 = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations: operations.clone(),
            ext: stellar_xdr::TransactionExt::V0,
        };

        let v1_envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx: tx_v1,
            signatures: vec![].try_into().unwrap(),
        });

        let extracted_ops = extract_operations(&v1_envelope).unwrap();
        assert_eq!(extracted_ops.len(), 1);
    }

    #[test]
    fn test_xdr_needs_simulation() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            HostFunction, InvokeHostFunctionOp, Memo, Operation, OperationBody, PaymentOp,
            ScSymbol, ScVal, SequenceNumber, Transaction, TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Test with payment operation (should not need simulation)
        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        assert!(!xdr_needs_simulation(&envelope).unwrap());

        // Test with InvokeHostFunction operation (should need simulation)
        let invoke_op = Operation {
            source_account: None,
            body: OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
                host_function: HostFunction::InvokeContract(stellar_xdr::InvokeContractArgs {
                    contract_address: stellar_xdr::ScAddress::Contract(stellar_xdr::ContractId(
                        stellar_xdr::Hash([0u8; 32]),
                    )),
                    function_name: ScSymbol("test".try_into().unwrap()),
                    args: vec![ScVal::U32(42)].try_into().unwrap(),
                }),
                auth: vec![].try_into().unwrap(),
            }),
        };

        let operations: VecM<Operation, 100> = vec![invoke_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        assert!(xdr_needs_simulation(&envelope).unwrap());
    }

    #[test]
    fn test_v0_to_v1_conversion() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, TimeBounds, TimePoint,
            TransactionV0, TransactionV0Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Create test V0 transaction with various fields
        let time_bounds = TimeBounds {
            min_time: TimePoint(1000),
            max_time: TimePoint(2000),
        };

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: Some(time_bounds.clone()),
            memo: Memo::Text("Test".as_bytes().to_vec().try_into().unwrap()),
            operations: operations.clone(),
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let sig = stellar_xdr::DecoratedSignature {
            hint: stellar_xdr::SignatureHint([1, 2, 3, 4]),
            signature: stellar_xdr::Signature(vec![0u8; 64].try_into().unwrap()),
        };

        let v0_envelope = TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![sig.clone()].try_into().unwrap(),
        };

        // Convert to V1
        let v1_envelope = convert_v0_to_v1_envelope(v0_envelope);

        // Verify conversion preserved all data
        assert_eq!(v1_envelope.tx.fee, 100);
        assert_eq!(v1_envelope.tx.seq_num.0, 42);
        assert_eq!(v1_envelope.tx.operations.len(), 1);
        assert_eq!(v1_envelope.signatures.len(), 1);

        // Check source account conversion
        if let MuxedAccount::Ed25519(key) = &v1_envelope.tx.source_account {
            assert_eq!(key.0, source_pk.0);
        } else {
            panic!("Expected Ed25519 source account");
        }

        // Check time bounds conversion
        if let stellar_xdr::Preconditions::Time(tb) = &v1_envelope.tx.cond {
            assert_eq!(tb.min_time.0, 1000);
            assert_eq!(tb.max_time.0, 2000);
        } else {
            panic!("Expected time bounds in preconditions");
        }

        // Check memo preservation
        if let Memo::Text(text) = &v1_envelope.tx.memo {
            assert_eq!(text.as_slice(), "Test".as_bytes());
        } else {
            panic!("Expected text memo");
        }
    }

    #[test]
    fn test_update_xdr_sequence_v0() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, TransactionV0,
            TransactionV0Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let mut envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![].try_into().unwrap(),
        });

        // Update sequence number
        let result = update_xdr_sequence(&mut envelope, 100);
        assert!(result.is_ok());

        // Verify the sequence was updated
        if let TransactionEnvelope::TxV0(e) = envelope {
            assert_eq!(e.tx.seq_num.0, 100);
        } else {
            panic!("Expected V0 envelope");
        }
    }

    #[test]
    fn test_update_xdr_sequence_v1() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction,
            TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let mut envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        // Update sequence number
        let result = update_xdr_sequence(&mut envelope, 200);
        assert!(result.is_ok());

        // Verify the sequence was updated
        if let TransactionEnvelope::Tx(e) = envelope {
            assert_eq!(e.tx.seq_num.0, 200);
        } else {
            panic!("Expected V1 envelope");
        }
    }

    #[test]
    fn test_update_xdr_sequence_fee_bump_fails() {
        // Create a fee-bump envelope
        let signed_xdr = get_signed_xdr();
        let inner_envelope = parse_transaction_xdr(&signed_xdr, true).unwrap();
        let fee_source = "GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ";
        let mut fee_bump_envelope =
            build_fee_bump_envelope(inner_envelope, fee_source, 10_000_000).unwrap();

        // Attempt to update sequence number on fee-bump should fail
        let result = update_xdr_sequence(&mut fee_bump_envelope, 100);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Cannot set sequence number on fee-bump transaction"));
    }

    #[test]
    fn test_update_xdr_fee_v0() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, TransactionV0,
            TransactionV0Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let mut envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![].try_into().unwrap(),
        });

        // Update fee
        let result = update_xdr_fee(&mut envelope, 500);
        assert!(result.is_ok());

        // Verify the fee was updated
        if let TransactionEnvelope::TxV0(e) = envelope {
            assert_eq!(e.tx.fee, 500);
        } else {
            panic!("Expected V0 envelope");
        }
    }

    #[test]
    fn test_update_xdr_fee_v1() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction,
            TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let mut envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        // Update fee
        let result = update_xdr_fee(&mut envelope, 1000);
        assert!(result.is_ok());

        // Verify the fee was updated
        if let TransactionEnvelope::Tx(e) = envelope {
            assert_eq!(e.tx.fee, 1000);
        } else {
            panic!("Expected V1 envelope");
        }
    }

    #[test]
    fn test_update_xdr_fee_fee_bump_fails() {
        // Create a fee-bump envelope
        let signed_xdr = get_signed_xdr();
        let inner_envelope = parse_transaction_xdr(&signed_xdr, true).unwrap();
        let fee_source = "GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ";
        let mut fee_bump_envelope =
            build_fee_bump_envelope(inner_envelope, fee_source, 10_000_000).unwrap();

        // Attempt to update fee on fee-bump should fail
        let result = update_xdr_fee(&mut fee_bump_envelope, 500);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Cannot set fee on fee-bump transaction"));
    }

    #[test]
    fn test_update_xdr_sequence_preserves_other_fields() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction,
            TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 5000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 300,
            seq_num: SequenceNumber(10),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::Text("Test".as_bytes().to_vec().try_into().unwrap()),
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let mut envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        // Update sequence number
        update_xdr_sequence(&mut envelope, 50).unwrap();

        // Verify other fields are preserved
        if let TransactionEnvelope::Tx(e) = envelope {
            assert_eq!(e.tx.seq_num.0, 50); // Updated
            assert_eq!(e.tx.fee, 300); // Preserved
            assert_eq!(e.tx.operations.len(), 1); // Preserved
            if let Memo::Text(text) = &e.tx.memo {
                assert_eq!(text.as_slice(), "Test".as_bytes()); // Preserved
            } else {
                panic!("Expected text memo");
            }
        } else {
            panic!("Expected V1 envelope");
        }
    }

    #[test]
    fn test_update_xdr_fee_preserves_other_fields() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction,
            TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 5000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 300,
            seq_num: SequenceNumber(10),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::Text("Test".as_bytes().to_vec().try_into().unwrap()),
            operations,
            ext: stellar_xdr::TransactionExt::V0,
        };

        let mut envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        // Update fee
        update_xdr_fee(&mut envelope, 750).unwrap();

        // Verify other fields are preserved
        if let TransactionEnvelope::Tx(e) = envelope {
            assert_eq!(e.tx.fee, 750); // Updated
            assert_eq!(e.tx.seq_num.0, 10); // Preserved
            assert_eq!(e.tx.operations.len(), 1); // Preserved
            if let Memo::Text(text) = &e.tx.memo {
                assert_eq!(text.as_slice(), "Test".as_bytes()); // Preserved
            } else {
                panic!("Expected text memo");
            }
        } else {
            panic!("Expected V1 envelope");
        }
    }

    #[test]
    fn test_extract_soroban_resource_fee_with_v1_data() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            LedgerFootprint, Memo, SequenceNumber, SorobanResources, SorobanTransactionData,
            SorobanTransactionDataExt, Transaction, TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();

        // Create Soroban transaction data with a resource fee
        let soroban_data = SorobanTransactionData {
            ext: SorobanTransactionDataExt::V0,
            resources: SorobanResources {
                footprint: LedgerFootprint {
                    read_only: vec![].try_into().unwrap(),
                    read_write: vec![].try_into().unwrap(),
                },
                instructions: 1000,
                disk_read_bytes: 100,
                write_bytes: 50,
            },
            resource_fee: 50000, // The resource fee we expect to extract
        };

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations: VecM::default(),
            ext: stellar_xdr::TransactionExt::V1(soroban_data),
        };

        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        let result = extract_soroban_resource_fee(&envelope);
        assert_eq!(result, Some(50000));
    }

    #[test]
    fn test_extract_soroban_resource_fee_with_v0_data() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, Transaction,
            TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionExt::V0, // V0 extension
        };

        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        let result = extract_soroban_resource_fee(&envelope);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_soroban_resource_fee_with_zero_fee() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            LedgerFootprint, Memo, SequenceNumber, SorobanResources, SorobanTransactionData,
            SorobanTransactionDataExt, Transaction, TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();

        // Create Soroban transaction data with zero resource fee
        let soroban_data = SorobanTransactionData {
            ext: SorobanTransactionDataExt::V0,
            resources: SorobanResources {
                footprint: LedgerFootprint {
                    read_only: vec![].try_into().unwrap(),
                    read_write: vec![].try_into().unwrap(),
                },
                instructions: 0,
                disk_read_bytes: 0,
                write_bytes: 0,
            },
            resource_fee: 0, // Zero resource fee
        };

        let tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations: VecM::default(),
            ext: stellar_xdr::TransactionExt::V1(soroban_data),
        };

        let envelope = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![].try_into().unwrap(),
        });

        let result = extract_soroban_resource_fee(&envelope);
        assert_eq!(result, None); // Should return None for zero fee
    }

    #[test]
    fn test_extract_soroban_resource_fee_from_fee_bump() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            DecoratedSignature, FeeBumpTransaction, FeeBumpTransactionEnvelope,
            FeeBumpTransactionInnerTx, LedgerFootprint, Memo, SequenceNumber, Signature,
            SignatureHint, SorobanResources, SorobanTransactionData, SorobanTransactionDataExt,
            Transaction, TransactionV1Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let fee_source_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        // Create Soroban transaction data with a resource fee
        let soroban_data = SorobanTransactionData {
            ext: SorobanTransactionDataExt::V0,
            resources: SorobanResources {
                footprint: LedgerFootprint {
                    read_only: vec![].try_into().unwrap(),
                    read_write: vec![].try_into().unwrap(),
                },
                instructions: 2000,
                disk_read_bytes: 200,
                write_bytes: 100,
            },
            resource_fee: 75000, // The resource fee we expect to extract
        };

        let inner_tx = Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(source_pk.0)),
            fee: 100,
            seq_num: SequenceNumber(42),
            cond: stellar_xdr::Preconditions::None,
            memo: Memo::None,
            operations: VecM::default(),
            ext: stellar_xdr::TransactionExt::V1(soroban_data),
        };

        // Add a signature to the inner transaction
        let sig = DecoratedSignature {
            hint: SignatureHint([1, 2, 3, 4]),
            signature: Signature(vec![5u8; 64].try_into().unwrap()),
        };

        let inner_envelope = TransactionV1Envelope {
            tx: inner_tx,
            signatures: vec![sig].try_into().unwrap(),
        };

        // Create fee-bump envelope
        let fee_bump_tx = FeeBumpTransaction {
            fee_source: MuxedAccount::Ed25519(Uint256(fee_source_pk.0)),
            fee: 10_000_000,
            inner_tx: FeeBumpTransactionInnerTx::Tx(inner_envelope),
            ext: stellar_xdr::FeeBumpTransactionExt::V0,
        };

        let fee_bump_envelope = TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope {
            tx: fee_bump_tx,
            signatures: vec![].try_into().unwrap(),
        });

        let result = extract_soroban_resource_fee(&fee_bump_envelope);
        assert_eq!(result, Some(75000));
    }

    #[test]
    fn test_extract_soroban_resource_fee_from_v0_envelope() {
        use stellar_strkey::ed25519::PublicKey;
        use stellar_xdr::{
            Memo, Operation, OperationBody, PaymentOp, SequenceNumber, TransactionV0,
            TransactionV0Envelope,
        };

        let source_pk =
            PublicKey::from_string("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
                .unwrap();
        let dest_pk =
            PublicKey::from_string("GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGSNFHEYVXM3XOJMDS674JZ")
                .unwrap();

        let payment_op = Operation {
            source_account: None,
            body: OperationBody::Payment(PaymentOp {
                destination: MuxedAccount::Ed25519(Uint256(dest_pk.0)),
                asset: stellar_xdr::Asset::Native,
                amount: 1000000,
            }),
        };

        let operations: VecM<Operation, 100> = vec![payment_op].try_into().unwrap();

        let tx_v0 = TransactionV0 {
            source_account_ed25519: Uint256(source_pk.0),
            fee: 100,
            seq_num: SequenceNumber(42),
            time_bounds: None,
            memo: Memo::None,
            operations,
            ext: stellar_xdr::TransactionV0Ext::V0,
        };

        let envelope = TransactionEnvelope::TxV0(TransactionV0Envelope {
            tx: tx_v0,
            signatures: vec![].try_into().unwrap(),
        });

        // V0 envelopes don't support Soroban, so should return None
        let result = extract_soroban_resource_fee(&envelope);
        assert_eq!(result, None);
    }
}

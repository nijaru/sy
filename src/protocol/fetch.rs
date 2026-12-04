use super::codec::{decode_control, encode_control};
use super::transfer::TRANSFER_BASIS_IDENTITY_LEN;
use super::{ProtocolError, RelativeWirePath, Result, SignatureBlockSize, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

// Path prefix, size, identity, three preservation booleans and compression.
pub(super) const MAX_FILE_FETCH_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 10 + 32 + 3 + 1;
// Conservatively budget a full u64 scalar for the (also semantically bounded) basis size.
pub(super) const MAX_DELTA_FETCH_BYTES: usize = MAX_FILE_FETCH_BYTES + 3 + 10 + 32;

/// Identity length shared with the transfer path basis (`FileBegin`).
pub const FETCH_IDENTITY_LEN: usize = TRANSFER_BASIS_IDENTITY_LEN;

/// Per-chunk compression intent, not a statement about the encoded response.
/// Only a smaller actual zstd payload earns a `Data` frame's COMPRESSED flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireFetchCompression {
    /// Send raw data without attempting compression.
    None,
    /// Sample first, then follow the elapsed-time model's transfer decision.
    Auto,
    /// Attempt every chunk, but retain raw data when it is not smaller as zstd.
    Always,
}

/// Client request for whole-file source data in a pull session.
///
/// The server qualifies the candidate, then holds one actual input version
/// across metadata and byte production. FileMetadata precedes requested
/// FileXattrs/FileAcls and bounded Data frames; FileEnd reports their BLAKE3
/// digest only after the producer validates and closes its input. The client
/// acknowledges after destination verification and publication.
///
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFileFetchRequest {
    pub path: RelativeWirePath,
    file_size: u64,
    identity: [u8; FETCH_IDENTITY_LEN],
    xattrs: bool,
    acls: bool,
    bsd_flags: bool,
    compression: WireFetchCompression,
}

impl WireFileFetchRequest {
    pub fn new(
        path: RelativeWirePath,
        file_size: u64,
        identity: [u8; FETCH_IDENTITY_LEN],
        compression: WireFetchCompression,
    ) -> Self {
        Self {
            path,
            file_size,
            identity,
            xattrs: false,
            acls: false,
            bsd_flags: false,
            compression,
        }
    }

    pub const fn compression(&self) -> WireFetchCompression {
        self.compression
    }

    pub const fn preserve_xattrs(&self) -> bool {
        self.xattrs
    }

    pub const fn preserve_acls(&self) -> bool {
        self.acls
    }

    pub const fn preserve_flags(&self) -> bool {
        self.bsd_flags
    }

    pub fn with_preservation(mut self, xattrs: bool, acls: bool, flags: bool) -> Self {
        self.xattrs |= xattrs;
        self.acls |= acls;
        self.bsd_flags |= flags;
        self
    }

    pub const fn file_size(&self) -> u64 {
        self.file_size
    }

    pub const fn identity(&self) -> [u8; FETCH_IDENTITY_LEN] {
        self.identity
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_FILE_FETCH_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FILE_FETCH_BYTES)
    }
}

/// Read-only delta PULL opener (v4). The basis identity is an opaque
/// client-owned OLD observation, never remote path or mutation authority.
/// The client awaits empty unflagged DeltaFetchReady before generating/uploading
/// signatures, then sends an unflagged SignatureEnd. Only after that exact phase
/// completes may the server send preservation/operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireDeltaFetchRequest {
    pub block_size: SignatureBlockSize,
    pub basis_size: u64,
    pub basis_identity: [u8; FETCH_IDENTITY_LEN],
    pub source: WireFileFetchRequest,
}

impl WireDeltaFetchRequest {
    fn validate_basis(block_size: SignatureBlockSize, basis_size: u64) -> Result<()> {
        if basis_size.div_ceil(u64::from(block_size.get()))
            > crate::transfer::delta::DEFAULT_MAX_BASIS_BLOCKS as u64
        {
            return Err(ProtocolError::InvalidField {
                field: "delta_fetch_basis",
                reason: "basis exceeds bounded signature index",
            });
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Bytes> {
        Self::validate_basis(self.block_size, self.basis_size)?;
        encode_control(self, MAX_DELTA_FETCH_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_DELTA_FETCH_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireDeltaFetchRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct RequestVisitor;

        impl<'de> Visitor<'de> for RequestVisitor {
            type Value = WireDeltaFetchRequest;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded delta fetch request")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let block_size = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                let basis_size = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                // Reject the resident index announcement before even copying the SOURCE path.
                WireDeltaFetchRequest::validate_basis(block_size, basis_size)
                    .map_err(A::Error::custom)?;
                let basis_identity = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                let source = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                Ok(WireDeltaFetchRequest {
                    block_size,
                    basis_size,
                    basis_identity,
                    source,
                })
            }
        }

        deserializer.deserialize_tuple(4, RequestVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn request(compression: WireFetchCompression) -> WireFileFetchRequest {
        let path =
            RelativeWirePath::from_components([b"dir".as_slice(), b"f\xff".as_slice()]).unwrap();
        WireFileFetchRequest::new(path, 4096, [7; 32], compression)
    }

    fn exact<T: std::fmt::Debug + PartialEq>(
        payload: &[u8],
        expected: &T,
        decode: fn(&[u8]) -> Result<T>,
    ) {
        assert_eq!(&decode(payload).unwrap(), expected);
        for length in 0..payload.len() {
            assert!(decode(&payload[..length]).is_err(), "prefix {length}");
        }
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn file_fetch_uses_typed_postcard_fields() {
        for (policy, tag) in [
            (WireFetchCompression::None, 0_u32),
            (WireFetchCompression::Auto, 1),
            (WireFetchCompression::Always, 2),
        ] {
            for selection in 0..8 {
                let [xattrs, acls, flags]: [bool; 3] =
                    std::array::from_fn(|bit| selection & (1 << bit) != 0);
                let request = request(policy).with_preservation(xattrs, acls, flags);
                let payload = postcard::to_allocvec(&(
                    request.path.as_encoded(),
                    4096_u64,
                    [7_u8; 32],
                    xattrs,
                    acls,
                    flags,
                    tag,
                ))
                .unwrap();
                assert_eq!(request.encode().unwrap().as_ref(), payload);
                exact(&payload, &request, WireFileFetchRequest::decode);
                assert_eq!(request.preserve_xattrs(), xattrs);
                assert_eq!(request.preserve_acls(), acls);
                assert_eq!(request.preserve_flags(), flags);
                assert_eq!(request.compression(), policy);
            }
        }
        let accumulated = request(WireFetchCompression::Auto)
            .with_preservation(true, false, false)
            .with_preservation(false, true, true);
        assert!(
            accumulated.preserve_xattrs()
                && accumulated.preserve_acls()
                && accumulated.preserve_flags()
        );
    }

    #[test]
    fn delta_fetch_uses_typed_postcard_fields() {
        let source = request(WireFetchCompression::Auto).with_preservation(true, false, true);
        let payload = postcard::to_allocvec(&(
            4096_u32,
            4097_u64,
            [9_u8; 32],
            (
                source.path.as_encoded(),
                4096_u64,
                [7_u8; 32],
                true,
                false,
                true,
                1_u32,
            ),
        ))
        .unwrap();
        let request = WireDeltaFetchRequest {
            source,
            block_size: SignatureBlockSize::new(4096).unwrap(),
            basis_size: 4097,
            basis_identity: [9; 32],
        };
        assert_eq!(request.encode().unwrap().as_ref(), payload);
        exact(&payload, &request, WireDeltaFetchRequest::decode);
    }

    #[test]
    fn file_fetch_rejects_invalid_booleans_and_compression() {
        for field in 0..3 {
            for invalid in 2..=u8::MAX {
                let mut booleans = [0_u8; 3];
                booleans[field] = invalid;
                let payload = postcard::to_allocvec(&(
                    request(WireFetchCompression::Auto).path.as_encoded(),
                    4096_u64,
                    [7_u8; 32],
                    booleans,
                    1_u32,
                ))
                .unwrap();
                assert!(WireFileFetchRequest::decode(&payload).is_err());
            }
        }
        for invalid in (3..=255_u32).chain([256, u32::MAX]) {
            let payload = postcard::to_allocvec(&(
                request(WireFetchCompression::Auto).path.as_encoded(),
                4096_u64,
                [7_u8; 32],
                false,
                false,
                false,
                invalid,
            ))
            .unwrap();
            assert!(WireFileFetchRequest::decode(&payload).is_err());
        }
    }

    #[test]
    fn delta_fetch_admits_index_bound_before_source_path_and_on_encode() {
        let source = request(WireFetchCompression::Auto);
        for block_size in [4096, super::super::signature::MAX_SIGNATURE_BLOCK_SIZE] {
            let max_basis =
                u64::from(block_size) * crate::transfer::delta::DEFAULT_MAX_BASIS_BLOCKS as u64;
            for size in [0, max_basis - 1, max_basis, max_basis + 1, u64::MAX] {
                let request = WireDeltaFetchRequest {
                    source: source.clone(),
                    block_size: SignatureBlockSize::new(block_size).unwrap(),
                    basis_size: size,
                    basis_identity: [9; 32],
                };
                let payload = postcard::to_allocvec(&(
                    block_size,
                    size,
                    [9_u8; 32],
                    (
                        source.path.as_encoded(),
                        4096_u64,
                        [7_u8; 32],
                        false,
                        false,
                        false,
                        1_u32,
                    ),
                ))
                .unwrap();
                if size <= max_basis {
                    assert_eq!(request.encode().unwrap().as_ref(), payload);
                    assert_eq!(WireDeltaFetchRequest::decode(&payload).unwrap(), request);
                } else {
                    assert!(matches!(
                        request.encode(),
                        Err(ProtocolError::InvalidField {
                            field: "delta_fetch_basis",
                            ..
                        })
                    ));
                    assert!(WireDeltaFetchRequest::decode(&payload).is_err());
                    assert!(postcard::from_bytes::<WireDeltaFetchRequest>(&payload).is_err());
                    // There is no identity or SOURCE field to deserialize here:
                    // semantic admission must fail before asking for either.
                    let prefix = postcard::to_allocvec(&(block_size, size)).unwrap();
                    assert_eq!(
                        postcard::from_bytes::<WireDeltaFetchRequest>(&prefix),
                        Err(postcard::Error::SerdeDeCustom)
                    );
                }
            }
        }
        for invalid in [0_u32, 4095, 4097, 2 * 1024 * 1024, u32::MAX] {
            let prefix = postcard::to_allocvec(&(invalid, 0_u64)).unwrap();
            assert_eq!(
                postcard::from_bytes::<WireDeltaFetchRequest>(&prefix),
                Err(postcard::Error::SerdeDeCustom)
            );
        }
    }

    #[test]
    fn fetch_controls_bound_paths_and_aggregate_before_deserialization() {
        let first = vec![b'a'; u16::MAX as usize];
        let second = vec![b'b'; MAX_WIRE_PATH_BYTES - 6 - first.len()];
        let path =
            RelativeWirePath::from_components([first.as_slice(), second.as_slice()]).unwrap();
        let source =
            WireFileFetchRequest::new(path, u64::MAX, [7; 32], WireFetchCompression::Always)
                .with_preservation(true, true, true);
        let payload = source.encode().unwrap();
        assert_eq!(payload.len(), MAX_FILE_FETCH_BYTES);
        assert_eq!(WireFileFetchRequest::decode(&payload).unwrap(), source);
        let block_size =
            SignatureBlockSize::new(super::super::signature::MAX_SIGNATURE_BLOCK_SIZE).unwrap();
        let delta = WireDeltaFetchRequest {
            source,
            block_size,
            basis_size: u64::from(block_size.get())
                * crate::transfer::delta::DEFAULT_MAX_BASIS_BLOCKS as u64,
            basis_identity: [9; 32],
        };
        let payload = delta.encode().unwrap();
        assert!(payload.len() <= MAX_DELTA_FETCH_BYTES);
        assert_eq!(WireDeltaFetchRequest::decode(&payload).unwrap(), delta);

        for invalid_path in [vec![0, 1, 0, 0], vec![b'a'; MAX_WIRE_PATH_BYTES + 1]] {
            let fields = (
                invalid_path.as_slice(),
                0_u64,
                [7_u8; 32],
                false,
                false,
                false,
                1_u32,
            );
            let payload = postcard::to_allocvec(&fields).unwrap();
            assert!(payload.len() <= MAX_FILE_FETCH_BYTES);
            assert!(WireFileFetchRequest::decode(&payload).is_err());
            let payload = postcard::to_allocvec(&(4096_u32, 0_u64, [9_u8; 32], fields)).unwrap();
            assert!(payload.len() <= MAX_DELTA_FETCH_BYTES);
            assert!(WireDeltaFetchRequest::decode(&payload).is_err());
        }
        let huge_claim = postcard::to_allocvec(&u64::MAX).unwrap();
        assert!(WireFileFetchRequest::decode(&huge_claim).is_err());
        let mut delta_claim = postcard::to_allocvec(&(4096_u32, 0_u64, [9_u8; 32])).unwrap();
        delta_claim.extend_from_slice(&huge_claim);
        assert!(WireDeltaFetchRequest::decode(&delta_claim).is_err());
        assert!(matches!(
            WireFileFetchRequest::decode(&vec![255; MAX_FILE_FETCH_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireDeltaFetchRequest::decode(&vec![255; MAX_DELTA_FETCH_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    proptest! {
        #[test]
        fn arbitrary_fetch_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireFileFetchRequest::decode(&payload);
            let _ = WireDeltaFetchRequest::decode(&payload);
        }

        #[test]
        fn fetch_messages_preserve_all_scalars(size in any::<u64>(), identity in any::<[u8;32]>(), basis_identity in any::<[u8;32]>(), basis_size in 0..=(4096_u64 * crate::transfer::delta::DEFAULT_MAX_BASIS_BLOCKS as u64)) {
            let path = request(WireFetchCompression::Auto).path;
            let source = WireFileFetchRequest::new(path, size, identity, WireFetchCompression::Auto);
            prop_assert_eq!(WireFileFetchRequest::decode(&source.encode().unwrap()).unwrap(), source.clone());
            let request = WireDeltaFetchRequest { source, block_size: SignatureBlockSize::new(4096).unwrap(), basis_size, basis_identity };
            prop_assert_eq!(WireDeltaFetchRequest::decode(&request.encode().unwrap()).unwrap(), request);
        }
    }
}

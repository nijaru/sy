//! Closed file/directory SOURCE metadata capture on a Metadata stream.
use super::acl::MAX_ACL_CONTROL_BYTES;
use super::codec::{decode_control, decode_control_seed, encode_control};
use super::file_metadata::MAX_FILE_METADATA_BYTES;
use super::xattr::MAX_XATTR_CONTROL_BYTES;
use super::{
    ProtocolError, RelativeWirePath, Result, WireAcl, WireFileMetadata, WireXattrResult,
    MAX_WIRE_PATH_BYTES,
};
use bytes::Bytes;
use serde::de::{DeserializeSeed, Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(crate) const METADATA_CAPTURE: u8 = 7;
const MAX_REQUEST: usize = 1 + 1 + 10 + 32 + 4 + 3 + MAX_WIRE_PATH_BYTES;
// The xattr contribution is conservative, not an attainable maximum.
const MAX_RESULT: usize =
    MAX_FILE_METADATA_BYTES + 1 + MAX_XATTR_CONTROL_BYTES + 1 + MAX_ACL_CONTROL_BYTES + 33;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireMetadataKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireMetadataCapture {
    pub path: RelativeWirePath,
    pub identity: [u8; 32],
    pub kind: WireMetadataKind,
    pub size: u64,
    xattrs: bool,
    acl: bool,
    flags: bool,
    pub directory_access: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireMetadataCaptureResult {
    pub metadata: WireFileMetadata,
    pub xattrs: Option<WireXattrResult>,
    pub acl: Option<WireAcl>,
    pub directory_acl: Option<[u8; 32]>,
}

impl Serialize for WireMetadataCapture {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        validate_extent(self.kind, self.size).map_err(serde::ser::Error::custom)?;
        validate_access(
            self.directory_access,
            self.kind,
            self.xattrs || self.acl || self.flags,
        )
        .map_err(serde::ser::Error::custom)?;
        (
            METADATA_CAPTURE,
            self.kind,
            self.size,
            self.identity,
            self.xattrs,
            self.acl,
            self.flags,
            self.directory_access,
            &self.path,
        )
            .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for WireMetadataCapture {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct CaptureVisitor;
        impl<'de> Visitor<'de> for CaptureVisitor {
            type Value = WireMetadataCapture;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an observed file or directory SOURCE capture")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let tag: u8 = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                if tag != METADATA_CAPTURE {
                    return Err(A::Error::custom(
                        "invalid SOURCE metadata capture operation",
                    ));
                }
                let kind = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let size = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                validate_extent(kind, size).map_err(A::Error::custom)?;
                let identity = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                let xattrs = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(4, &self))?;
                let acl = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(5, &self))?;
                let flags = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(6, &self))?;
                let directory_access: bool = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(7, &self))?;
                validate_access(directory_access, kind, xattrs || acl || flags)
                    .map_err(A::Error::custom)?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(8, &self))?;
                Ok(WireMetadataCapture {
                    path,
                    identity,
                    kind,
                    size,
                    xattrs,
                    acl,
                    flags,
                    directory_access,
                })
            }
        }
        deserializer.deserialize_tuple(9, CaptureVisitor)
    }
}

fn validate_access(requested: bool, kind: WireMetadataKind, preservation: bool) -> Result<()> {
    if requested && (kind != WireMetadataKind::Directory || preservation) {
        return Err(ProtocolError::InvalidMessage(
            "directory access capture requires a directory and no other demands",
        ));
    }
    Ok(())
}

fn validate_extent(kind: WireMetadataKind, size: u64) -> Result<()> {
    if kind == WireMetadataKind::Directory && size != 0 {
        Err(ProtocolError::InvalidMessage(
            "SOURCE directory capture has a byte extent",
        ))
    } else {
        Ok(())
    }
}

impl WireMetadataCapture {
    pub fn new(
        path: RelativeWirePath,
        identity: [u8; 32],
        kind: WireMetadataKind,
        size: u64,
        xattrs: bool,
        acl: bool,
        flags: bool,
    ) -> Self {
        Self {
            path,
            identity,
            kind,
            size,
            xattrs,
            acl,
            flags,
            directory_access: false,
        }
    }
    pub fn xattrs(&self) -> bool {
        self.xattrs
    }
    pub fn acl(&self) -> bool {
        self.acl
    }
    pub fn flags(&self) -> bool {
        self.flags
    }
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_REQUEST)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_REQUEST)
    }
}

impl WireMetadataCaptureResult {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_RESULT)
    }
    pub fn decode(payload: &[u8], request: &WireMetadataCapture) -> Result<Self> {
        decode_control_seed(payload, MAX_RESULT, CaptureResultSeed(request))
    }
}

// Bind scalar metadata to the request before owning preservation. Each field
// checks its requested presence before its body can allocate.
struct CaptureResultSeed<'a>(&'a WireMetadataCapture);
impl<'de> DeserializeSeed<'de> for CaptureResultSeed<'_> {
    type Value = WireMetadataCaptureResult;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(4, self)
    }
}
impl<'de> Visitor<'de> for CaptureResultSeed<'_> {
    type Value = WireMetadataCaptureResult;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SOURCE metadata matching the capture request")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let metadata: WireFileMetadata = seq
            .next_element()?
            .ok_or_else(|| A::Error::invalid_length(0, &self))?;
        if metadata.size() != self.0.size || metadata.bsd_flags().is_some() != self.0.flags {
            return Err(A::Error::custom(
                "SOURCE metadata does not match capture request",
            ));
        }
        let xattrs = seq
            .next_element_seed(RequestedField::<WireXattrResult>::new(self.0.xattrs))?
            .ok_or_else(|| A::Error::invalid_length(1, &self))?;
        let acl = seq
            .next_element_seed(RequestedField::<WireAcl>::new(self.0.acl))?
            .ok_or_else(|| A::Error::invalid_length(2, &self))?;
        let directory_acl = seq
            .next_element::<Option<[u8; 32]>>()?
            .ok_or_else(|| A::Error::invalid_length(3, &self))?;
        if directory_acl.is_some() && !self.0.directory_access {
            return Err(A::Error::custom("unrequested directory ACL digest"));
        }
        Ok(WireMetadataCaptureResult {
            metadata,
            xattrs,
            acl,
            directory_acl,
        })
    }
}

// Inspect presence before delegating to the allocating field deserializer.
struct RequestedField<T> {
    requested: bool,
    marker: std::marker::PhantomData<T>,
}
impl<T> RequestedField<T> {
    fn new(requested: bool) -> Self {
        Self {
            requested,
            marker: std::marker::PhantomData,
        }
    }
}
impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for RequestedField<T> {
    type Value = Option<T>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_option(self)
    }
}
impl<'de, T: Deserialize<'de>> Visitor<'de> for RequestedField<T> {
    type Value = Option<T>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("exactly the requested preservation field presence")
    }
    fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        if self.requested {
            Err(E::custom("requested SOURCE preservation is absent"))
        } else {
            Ok(None)
        }
    }
    fn visit_some<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        if !self.requested {
            return Err(D::Error::custom(
                "unrequested SOURCE preservation is present",
            ));
        }
        T::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::domain::Timestamp;

    fn request(fields: u8) -> WireMetadataCapture {
        WireMetadataCapture::new(
            RelativeWirePath::from_components([b"file\xff".as_slice()]).unwrap(),
            [7; 32],
            WireMetadataKind::File,
            u64::MAX,
            fields & 1 != 0,
            fields & 2 != 0,
            fields & 4 != 0,
        )
    }
    #[test]
    fn independent_typed_capture_request_fixture() {
        let request = request(7);
        let fixture = postcard::to_allocvec(&(
            METADATA_CAPTURE,
            0_u32,
            u64::MAX,
            [7_u8; 32],
            true,
            true,
            true,
            false,
            request.path.as_encoded(),
        ))
        .unwrap();
        assert_eq!(WireMetadataCapture::decode(&fixture).unwrap(), request);
        assert_eq!(request.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn independent_typed_capture_result_fixture() {
        let request = request(7);
        let fixture = postcard::to_allocvec(&(
            (
                u64::MAX,
                Some(0o750_u32),
                (-1_i64, 999_999_999_u32),
                Some(u32::MAX),
            ),
            Some(vec![(b"user.a".as_slice(), b"\0\xff".as_slice())]),
            Some("opaque\0ACL"),
            None::<[u8; 32]>,
        ))
        .unwrap();
        let result = WireMetadataCaptureResult::decode(&fixture, &request).unwrap();
        assert_eq!(result.metadata.size(), u64::MAX);
        assert_eq!(result.metadata.unix_mode(), Some(0o750));
        assert_eq!(
            result.metadata.modified(),
            Timestamp::new(-1, 999_999_999).unwrap()
        );
        assert_eq!(result.metadata.bsd_flags(), Some(u32::MAX));
        assert_eq!(
            result.xattrs.as_ref().unwrap().entries()[0].value(),
            b"\0\xff"
        );
        assert_eq!(result.acl.as_ref().unwrap().text(), "opaque\0ACL");
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn directory_capture_has_no_byte_extent_and_keeps_explicit_preservation_demands() {
        for fields in (0..8).chain([8]) {
            let mut request = request(fields);
            request.kind = WireMetadataKind::Directory;
            request.size = 0;
            request.directory_access = fields & 8 != 0;
            assert_eq!(
                WireMetadataCapture::decode(&request.encode().unwrap()).unwrap(),
                request
            );
            let result = WireMetadataCaptureResult {
                metadata: WireFileMetadata::new(
                    0,
                    Some(0o750),
                    Timestamp::new(-1, 999999999).unwrap(),
                    request.flags().then_some(0),
                )
                .unwrap(),
                xattrs: request
                    .xattrs()
                    .then(|| WireXattrResult::new(vec![]).unwrap()),
                acl: request.acl().then(|| WireAcl::new(String::new()).unwrap()),
                directory_acl: request.directory_access.then_some([7; 32]),
            };
            assert_eq!(
                WireMetadataCaptureResult::decode(&result.encode().unwrap(), &request).unwrap(),
                result
            );
            let oversized = WireMetadataCaptureResult {
                metadata: WireFileMetadata::new(
                    1,
                    Some(0o750),
                    Timestamp::UNIX_EPOCH,
                    result.metadata.bsd_flags(),
                )
                .unwrap(),
                ..result
            };
            assert!(
                WireMetadataCaptureResult::decode(&oversized.encode().unwrap(), &request).is_err()
            );
            request.size = 1;
            assert!(request.encode().is_err());
            let bad = (
                METADATA_CAPTURE,
                1_u32,
                1_u64,
                [7_u8; 32],
                fields & 1 != 0,
                fields & 2 != 0,
                fields & 4 != 0,
                request.directory_access,
                request.path.as_encoded(),
            );
            assert!(WireMetadataCapture::decode(&postcard::to_allocvec(&bad).unwrap()).is_err());
        }
    }

    #[test]
    fn closed_capture_round_trips_all_demands_and_explicit_empty_preservation() {
        for fields in 0..8 {
            let request = request(fields);
            let bytes = request.encode().unwrap();
            assert_eq!(bytes[0], METADATA_CAPTURE);
            assert_eq!(WireMetadataCapture::decode(&bytes).unwrap(), request);
            let result = WireMetadataCaptureResult {
                metadata: WireFileMetadata::new(
                    u64::MAX,
                    Some(0),
                    Timestamp::new(-1, 999_999_999).unwrap(),
                    request.flags().then_some(u32::MAX),
                )
                .unwrap(),
                xattrs: request
                    .xattrs()
                    .then(|| WireXattrResult::new(vec![]).unwrap()),
                acl: request.acl().then(|| WireAcl::new(String::new()).unwrap()),
                directory_acl: None,
            };
            let bytes = result.encode().unwrap();
            assert_eq!(
                WireMetadataCaptureResult::decode(&bytes, &request).unwrap(),
                result
            );
            for len in 0..bytes.len() {
                assert!(WireMetadataCaptureResult::decode(&bytes[..len], &request).is_err());
            }
            let mut extra = bytes.to_vec();
            extra.push(0);
            assert!(WireMetadataCaptureResult::decode(&extra, &request).is_err());
            for other in 0..8 {
                if other != fields {
                    assert!(
                        WireMetadataCaptureResult::decode(&bytes, &self::request(other)).is_err()
                    );
                }
            }
        }
    }
    proptest::proptest! {
        #[test]
        fn arbitrary_capture_controls_and_results_never_panic(
            payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096),
        ) {
            let _ = WireMetadataCapture::decode(&payload);
            let _ = WireMetadataCaptureResult::decode(&payload, &request(7));
        }
    }

    #[test]
    fn contextual_reply_refusals_precede_missing_preservation_bodies() {
        let metadata = (u64::MAX, Some(0_u32), (0_i64, 0_u32), None::<u32>);
        let cases = [
            (
                request(0),
                postcard::to_allocvec(&(metadata, 1_u8)).unwrap(),
            ),
            (
                request(1),
                postcard::to_allocvec(&(metadata, 0_u8)).unwrap(),
            ),
            (
                request(0),
                postcard::to_allocvec(&(metadata, 0_u8, 1_u8)).unwrap(),
            ),
            (
                request(2),
                postcard::to_allocvec(&(metadata, 0_u8, 0_u8)).unwrap(),
            ),
            (
                request(0),
                postcard::to_allocvec(&(0_u64, Some(0_u32), (0_i64, 0_u32), None::<u32>)).unwrap(),
            ),
            (
                request(0),
                postcard::to_allocvec(&(u64::MAX, Some(0_u32), (0_i64, 0_u32), Some(0_u32)))
                    .unwrap(),
            ),
            (request(4), postcard::to_allocvec(&metadata).unwrap()),
        ];
        for (request, prefix) in cases {
            // A missing body would otherwise produce DeserializeUnexpectedEnd.
            let mut deserializer = postcard::Deserializer::from_bytes(&prefix);
            assert_eq!(
                CaptureResultSeed(&request)
                    .deserialize(&mut deserializer)
                    .unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
            assert!(WireMetadataCaptureResult::decode(&prefix, &request).is_err());
        }
    }

    #[test]
    fn request_tags_and_booleans_are_strict() {
        for tag in 0..=u8::MAX {
            if tag != METADATA_CAPTURE {
                assert_eq!(
                    postcard::from_bytes::<WireMetadataCapture>(&[tag]).unwrap_err(),
                    postcard::Error::SerdeDeCustom
                );
            }
        }
        let directory_extent = postcard::to_allocvec(&(METADATA_CAPTURE, 1_u32, 1_u64)).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireMetadataCapture>(&directory_extent).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        for tag in 2_u32..=255 {
            let unknown_kind = postcard::to_allocvec(&(METADATA_CAPTURE, tag)).unwrap();
            assert!(postcard::from_bytes::<WireMetadataCapture>(&unknown_kind).is_err());
        }
        let value = request(7);
        let prefix =
            postcard::to_allocvec(&(METADATA_CAPTURE, 0_u32, u64::MAX, [7_u8; 32])).unwrap();
        for index in 0..4 {
            for tag in 2..=u8::MAX {
                let mut bytes = value.encode().unwrap().to_vec();
                bytes[prefix.len() + index] = tag;
                assert!(WireMetadataCapture::decode(&bytes).is_err());
                assert!(postcard::from_bytes::<WireMetadataCapture>(&bytes).is_err());
            }
        }
    }

    #[test]
    fn request_exact_maximum_and_result_individual_maxima_fit() {
        use super::super::{WireXattr, MAX_ACL_TEXT_BYTES, MAX_XATTR_TOTAL_BYTES};
        let mut request = request(7);
        request.path = RelativeWirePath::from_components([
            vec![255; 65_535],
            vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 6],
        ])
        .unwrap();
        let bytes = request.encode().unwrap();
        assert_eq!(bytes.len(), MAX_REQUEST);
        assert_eq!(WireMetadataCapture::decode(&bytes).unwrap(), request);
        assert_eq!(
            postcard::from_bytes::<WireMetadataCapture>(&bytes).unwrap(),
            request
        );
        assert!(
            matches!(WireMetadataCapture::decode(&vec![255; MAX_REQUEST + 1]),
            Err(ProtocolError::PayloadTooLarge { len, max }) if len == MAX_REQUEST + 1 && max == MAX_REQUEST)
        );
        let result = WireMetadataCaptureResult {
            metadata: WireFileMetadata::new(
                u64::MAX,
                Some(0o7777),
                Timestamp::new(i64::MIN, 999_999_999).unwrap(),
                Some(u32::MAX),
            )
            .unwrap(),
            xattrs: Some(
                WireXattrResult::new(vec![WireXattr::new(
                    Bytes::from_static(b"a"),
                    vec![255; MAX_XATTR_TOTAL_BYTES - 1],
                )
                .unwrap()])
                .unwrap(),
            ),
            acl: Some(WireAcl::new("a".repeat(MAX_ACL_TEXT_BYTES)).unwrap()),
            directory_acl: None,
        };
        let bytes = result.encode().unwrap();
        assert!(bytes.len() <= MAX_RESULT);
        assert_eq!(
            WireMetadataCaptureResult::decode(&bytes, &request).unwrap(),
            result
        );
        assert_eq!(
            postcard::from_bytes::<WireMetadataCaptureResult>(&bytes).unwrap(),
            result
        );
    }

    proptest::proptest! {
        #[test]
        fn native_capture_scalars_and_preservation_presence_match_independent_schema(
            component in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..256),
            identity in proptest::prelude::any::<[u8; 32]>(),
            directory in proptest::prelude::any::<bool>(),
            size in proptest::prelude::any::<u64>(),
            fields in 0_u8..16,
            mode in proptest::option::of(0_u32..=0o7777),
            seconds in proptest::prelude::any::<i64>(),
            nanos in 0_u32..1_000_000_000,
            flags in proptest::prelude::any::<u32>(),
        ) {
            let size = if directory { 0 } else { size };
            let path = RelativeWirePath::from_components([component]).unwrap();
            let mut request = WireMetadataCapture::new(path.clone(), identity,
                if directory { WireMetadataKind::Directory } else { WireMetadataKind::File }, size,
                fields & 1 != 0, fields & 2 != 0, fields & 4 != 0);
            request.directory_access = directory && fields == 8;
            let fixture = postcard::to_allocvec(&(METADATA_CAPTURE, u32::from(directory), size, identity,
                request.xattrs(), request.acl(), request.flags(), request.directory_access, path.as_encoded())).unwrap();
            let encoded = request.encode().unwrap();
            proptest::prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            proptest::prop_assert_eq!(WireMetadataCapture::decode(&fixture).unwrap(), request.clone());
            let result = WireMetadataCaptureResult {
                metadata: WireFileMetadata::new(size, mode, Timestamp::new(seconds, nanos).unwrap(), request.flags().then_some(flags)).unwrap(),
                xattrs: request.xattrs().then(|| WireXattrResult::new(vec![]).unwrap()),
                acl: request.acl().then(|| WireAcl::new(String::new()).unwrap()),
                directory_acl: request.directory_access.then_some([8; 32]),
            };
            let fixture = postcard::to_allocvec(&((size, mode, (seconds, nanos), request.flags().then_some(flags)),
                request.xattrs().then(Vec::<(&[u8], &[u8])>::new), request.acl().then_some(""),
                request.directory_access.then_some([8_u8; 32]))).unwrap();
            let encoded = result.encode().unwrap();
            proptest::prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            proptest::prop_assert_eq!(WireMetadataCaptureResult::decode(&fixture, &request).unwrap(), result.clone());
            proptest::prop_assert_eq!(postcard::from_bytes::<WireMetadataCaptureResult>(&fixture).unwrap(), result);
        }
    }

    #[test]
    fn malformed_controls_and_nested_preservation_remain_bounded() {
        use super::super::{MAX_ACL_TEXT_BYTES, MAX_XATTR_ENTRIES};
        let request = request(3);
        let bytes = request.encode().unwrap();
        for len in 0..bytes.len() {
            assert!(WireMetadataCapture::decode(&bytes[..len]).is_err());
        }
        let mut extra = bytes.to_vec();
        extra.push(0);
        assert!(WireMetadataCapture::decode(&extra).is_err());
        let oversized = vec![0_u8; MAX_WIRE_PATH_BYTES + 1];
        let bad = postcard::to_allocvec(&(
            METADATA_CAPTURE,
            0_u32,
            0_u64,
            [7_u8; 32],
            false,
            false,
            false,
            false,
            oversized.as_slice(),
        ))
        .unwrap();
        assert!(bad.len() <= MAX_REQUEST);
        assert!(WireMetadataCapture::decode(&bad).is_err());

        let metadata = (request.size, Some(0o640_u32), (0_i64, 0_u32), None::<u32>);
        let mut count_prefix = postcard::to_allocvec(&(metadata, 1_u8)).unwrap();
        count_prefix.extend(postcard::to_allocvec(&(MAX_XATTR_ENTRIES + 1)).unwrap());
        assert!(WireMetadataCaptureResult::decode(&count_prefix, &request).is_err());
        assert_eq!(
            postcard::from_bytes::<WireMetadataCaptureResult>(&count_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let huge_acl = "x".repeat(MAX_ACL_TEXT_BYTES + 1);
        let bad = postcard::to_allocvec(&(
            metadata,
            Some(Vec::<(&[u8], &[u8])>::new()),
            Some(huge_acl.as_str()),
        ))
        .unwrap();
        assert!(WireMetadataCaptureResult::decode(&bad, &request).is_err());
        assert!(postcard::from_bytes::<WireMetadataCaptureResult>(&bad).is_err());
        let invalid_mode = postcard::to_allocvec(&(request.size, Some(0o10000_u32))).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireMetadataCaptureResult>(&invalid_mode).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(
            matches!(WireMetadataCaptureResult::decode(&vec![255; MAX_RESULT + 1], &request),
            Err(ProtocolError::PayloadTooLarge { len, max }) if len == MAX_RESULT + 1 && max == MAX_RESULT)
        );
    }
}

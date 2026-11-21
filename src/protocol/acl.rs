use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};

/// Hard cap on exacl unified-entry text, shared by source reads and mutations.
pub const MAX_ACL_TEXT_BYTES: usize = 64 * 1024;
// A bounded UTF-8 string has at most a three-byte Postcard length prefix.
pub(super) const MAX_ACL_CONTROL_BYTES: usize = MAX_ACL_TEXT_BYTES + 3;

/// Ordered exacl text with decimal Linux UID/GIDs or raw macOS UUIDs as
/// principals, never account names. An empty string requests clearing the ACL.
/// Native endpoints validate principal syntax; the codec preserves text/order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct WireAcl {
    text: String,
}

impl WireAcl {
    pub fn new(text: String) -> Result<Self> {
        validate_text(&text)?;
        Ok(Self { text })
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_ACL_CONTROL_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_ACL_CONTROL_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireAcl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = <&str>::deserialize(deserializer)?;
        validate_text(text).map_err(serde::de::Error::custom)?;
        Ok(Self {
            text: text.to_owned(),
        })
    }
}

fn validate_text(text: &str) -> Result<()> {
    if text.len() > MAX_ACL_TEXT_BYTES {
        return Err(ProtocolError::AclTextTooLarge {
            len: text.len(),
            max: MAX_ACL_TEXT_BYTES,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WireAclResult {
    acl: WireAcl,
}
impl WireAclResult {
    pub fn new(acl: WireAcl) -> Self {
        Self { acl }
    }
    pub const fn acl(&self) -> &WireAcl {
        &self.acl
    }
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_ACL_CONTROL_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_ACL_CONTROL_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn typed_acl_fixture_matches_independent_text() {
        let text = "deny::user:ffffeeee-dddd-cccc-bbbb-aaaa00000000:write\nallow::user:0:read\n";
        let fixture = postcard::to_allocvec(&text).unwrap();
        let result = WireAclResult::decode(&fixture).unwrap();
        assert_eq!(result.acl().text(), text);
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn acl_text_round_trips_including_explicit_clear() {
        for text in ["", "allow::user:0:read\n", "allow::user:ffffeeee-dddd-cccc-bbbb-aaaa00000000:read\ndeny::user:ffffeeee-dddd-cccc-bbbb-aaaa00000000:write\n"] {
            let result = WireAclResult::new(WireAcl::new(text.to_owned()).unwrap());
            assert_eq!(result.acl().encode().unwrap().as_ref(), postcard::to_allocvec(&text).unwrap());
            let encoded = result.encode().unwrap();
            assert_eq!(WireAclResult::decode(&encoded).unwrap(), result);
            for len in 0..encoded.len() {
                assert!(WireAclResult::decode(&encoded[..len]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireAclResult::decode(&trailing).is_err());
        }
    }
    #[test]
    fn acl_bounds_utf8_and_direct_serde_preserve_the_constructor_contract() {
        let text = "é".repeat(MAX_ACL_TEXT_BYTES / 2);
        let acl = WireAcl::new(text.clone()).unwrap();
        let encoded = acl.encode().unwrap();
        assert_eq!(encoded.len(), MAX_ACL_CONTROL_BYTES);
        assert_eq!(WireAcl::decode(&encoded).unwrap(), acl);
        assert_eq!(postcard::from_bytes::<WireAcl>(&encoded).unwrap(), acl);
        assert_eq!(WireAclResult::new(acl).encode().unwrap(), encoded);

        let oversized = format!("{text}x");
        assert!(matches!(
            WireAcl::new(oversized.clone()),
            Err(ProtocolError::AclTextTooLarge { .. })
        ));
        let payload = postcard::to_allocvec(&oversized).unwrap();
        assert!(matches!(
            WireAcl::decode(&payload),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert_eq!(
            postcard::from_bytes::<WireAcl>(&payload),
            Err(postcard::Error::SerdeDeCustom)
        );
        assert_eq!(
            postcard::from_bytes::<WireAclResult>(&payload),
            Err(postcard::Error::SerdeDeCustom)
        );

        let invalid_utf8 = postcard::to_allocvec(&[0xff_u8, 0xfe].as_slice()).unwrap();
        assert!(WireAcl::decode(&invalid_utf8).is_err());
        assert!(postcard::from_bytes::<WireAcl>(&invalid_utf8).is_err());
        let claimed = postcard::to_allocvec(&usize::MAX).unwrap();
        assert!(WireAcl::decode(&claimed).is_err());

        // Syntax and principal interpretation belong to native endpoints.
        let opaque = "é\0not native ACL syntax\n";
        assert_eq!(
            WireAcl::decode(&postcard::to_allocvec(opaque).unwrap())
                .unwrap()
                .text(),
            opaque
        );
        let oversized_frame = vec![0xff; MAX_ACL_CONTROL_BYTES + 1];
        assert!(matches!(
            WireAclResult::decode(&oversized_frame),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }
    proptest! {
        #[test]
        fn arbitrary_acl_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..8192)) {
            let _ = WireAcl::decode(&payload);
            let _ = WireAclResult::decode(&payload);
        }
    }
}

use super::{ProtocolError, Result};
use bitflags::bitflags;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::fmt;

const MAX_BUILD_ID_BYTES: usize = 128;
// Four u16 varints, one u64 varint, two platform bytes and a string length.
pub(super) const MAX_HELLO_BYTES: usize = MAX_BUILD_ID_BYTES + 12 + 10 + 2 + 2;

#[derive(Serialize, Deserialize)]
struct EncodedClientHello<'a> {
    versions: [[u16; 2]; 2],
    capabilities: u64,
    platform: [u8; 2],
    #[serde(borrow)]
    build_id: &'a str,
}

#[derive(Serialize, Deserialize)]
struct EncodedServerHello<'a> {
    version: [u16; 2],
    capabilities: u64,
    platform: [u8; 2],
    #[serde(borrow)]
    build_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{}.{}", self.major, self.minor)
    }
}

pub const PROTOCOL_V5: ProtocolVersion = ProtocolVersion::new(5, 0);

/// Both handshake entrypoints reject other schemas before opening operands.
pub const SUPPORTED_VERSIONS: VersionRange = VersionRange::exact(PROTOCOL_V5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRange {
    pub min: ProtocolVersion,
    pub max: ProtocolVersion,
}

impl VersionRange {
    pub fn new(min: ProtocolVersion, max: ProtocolVersion) -> Result<Self> {
        if min > max {
            return Err(ProtocolError::InvalidField {
                field: "version_range",
                reason: "minimum version is greater than maximum version",
            });
        }
        Ok(Self { min, max })
    }

    pub const fn exact(version: ProtocolVersion) -> Self {
        Self {
            min: version,
            max: version,
        }
    }
}

impl fmt::Display for VersionRange {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.min == self.max {
            self.min.fmt(output)
        } else {
            write!(output, "{}–{}", self.min, self.max)
        }
    }
}

pub fn negotiate_version(client: VersionRange, server: VersionRange) -> Result<ProtocolVersion> {
    let lower = client.min.max(server.min);
    let upper = client.max.min(server.max);
    if lower > upper {
        return Err(ProtocolError::NoCompatibleVersion { client, server });
    }
    Ok(upper)
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CapabilitySet: u64 {
        const ATOMIC_REPLACE = 1 << 0;
        const STAGED_WRITE = 1 << 1;
        const RANDOM_READ = 1 << 2;
        const RANDOM_WRITE = 1 << 3;
        const REFLINK = 1 << 4;
        const SPARSE = 1 << 5;
        const XATTR = 1 << 6;
        const ACL = 1 << 7;
        const HARDLINK = 1 << 8;
        const BSD_FLAGS = 1 << 9;
        const BLAKE3 = 1 << 10;
        const ROLLING_SIGNATURES = 1 << 11;
        const MULTIPLEXING = 1 << 12;
        const RAW_PATHS = 1 << 13;
        /// Peer can receive zstd-compressed `Data` frame payloads (flag
        /// COMPRESSED). Bounded by the same frame payload cap; the flag must
        /// appear only on frames whose payload is actually compressed.
        const ZSTD = 1 << 14;
        /// Read-only delta generation from uploaded bounded OLD signatures.
        const DELTA_PULL = 1 << 15;
        /// ServerHello only: the client must admit at most one file operation
        /// at a time, including directory preparation and finalization.
        const SERIAL_FILE_WINDOW = 1 << 16;
        /// Supports the tree spelling extension; the namespace begin reply
        /// reports whether the held destination actually supports it.
        const TREE_SPELLING = 1 << 17;
        /// Pull tree scans can carry protection-only pruned names.
        const PRUNED_SOURCE_ENTRIES = 1 << 18;
        /// Read-only batch qualification of originally observed OLD parents.
        const NAMESPACE_PARENT_BATCH = 1 << 19;
        /// Bounded capture of predicted-absent destination directories.
        const NAMESPACE_NEW_PARENT_BATCH = 1 << 20;
        /// Destination scans can return original directory profiles.
        const NAMESPACE_SCAN_PROFILES = 1 << 21;
        /// An agent can apply a final parent write check before sealing.
        const NAMESPACE_SEAL_WRITES = 1 << 22;
        /// Profiled OLD scans can return up to four positional profile frames.
        const NAMESPACE_SCAN_PROFILE_BATCHES = 1 << 23;
        /// ServerHello only: this agent has headroom for 128 PUSH operations.
        const WIDE_PUSH_WINDOW = 1 << 24;
        /// The agent can enable predicted-absent parent batches on uniform trees.
        const NAMESPACE_UNIFORM_NEW_PARENTS = 1 << 25;
        const MKDIR_CHAINS = 1 << 26;
        const FINALIZE_CHAINS = 1 << 27;
        /// ServerHello only: this agent admits 256 concurrent PUSH files
        /// instead of 128 when the client selects its wide file lane. Both
        /// routers raise their active-stream cap to 512 under negotiation.
        const WIDE_FILE_WINDOW = 1 << 28;
        /// Bounded, ordered pages of basic whole-file SOURCE captures.
        const FETCH_PAGE = 1 << 29;
        /// Read-only basic directory observations on bounded page streams.
        const DIRECTORY_PAGE = 1 << 30;
        const PUBLISH_PAGE = 1 << 31;
        const PUSH_DIRECTORY_PAGE = 1 << 32;
        /// ServerHello only: native hash and ignore reads are bounded
        /// independently of the number of outstanding PULL queries.
        const BOUNDED_PREFLIGHT_READS = 1 << 33;
    }
}

impl Serialize for CapabilitySet {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.bits().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CapabilitySet {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(Self::from_bits_retain(u64::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformOs {
    Linux,
    Macos,
    Windows,
    Other(u8),
}

impl PlatformOs {
    pub(super) const fn encode(self) -> u8 {
        match self {
            Self::Linux => 1,
            Self::Macos => 2,
            Self::Windows => 3,
            Self::Other(value) => value,
        }
    }

    pub(super) const fn decode(value: u8) -> Self {
        match value {
            1 => Self::Linux,
            2 => Self::Macos,
            3 => Self::Windows,
            other => Self::Other(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformArch {
    X86_64,
    Aarch64,
    X86,
    Other(u8),
}

impl PlatformArch {
    pub(super) const fn encode(self) -> u8 {
        match self {
            Self::X86_64 => 1,
            Self::Aarch64 => 2,
            Self::X86 => 3,
            Self::Other(value) => value,
        }
    }

    pub(super) const fn decode(value: u8) -> Self {
        match value {
            1 => Self::X86_64,
            2 => Self::Aarch64,
            3 => Self::X86,
            other => Self::Other(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub os: PlatformOs,
    pub arch: PlatformArch,
}

impl Platform {
    pub const fn current() -> Self {
        Self {
            os: current_os(),
            arch: current_arch(),
        }
    }

    fn to_wire(self) -> [u8; 2] {
        [self.os.encode(), self.arch.encode()]
    }

    fn from_wire([os, arch]: [u8; 2]) -> Self {
        Self {
            os: PlatformOs::decode(os),
            arch: PlatformArch::decode(arch),
        }
    }
}

const fn current_os() -> PlatformOs {
    #[cfg(target_os = "linux")]
    {
        return PlatformOs::Linux;
    }
    #[cfg(target_os = "macos")]
    {
        return PlatformOs::Macos;
    }
    #[cfg(target_os = "windows")]
    {
        return PlatformOs::Windows;
    }
    #[allow(unreachable_code)]
    PlatformOs::Other(0)
}

const fn current_arch() -> PlatformArch {
    #[cfg(target_arch = "x86_64")]
    {
        return PlatformArch::X86_64;
    }
    #[cfg(target_arch = "aarch64")]
    {
        return PlatformArch::Aarch64;
    }
    #[cfg(target_arch = "x86")]
    {
        return PlatformArch::X86;
    }
    #[allow(unreachable_code)]
    PlatformArch::Other(0)
}

/// First client control message. It negotiates protocol mechanics only.
///
/// Remote roots and operation direction deliberately do not appear here. The
/// peer platform must be known before a target-native root path is interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHello {
    pub versions: VersionRange,
    pub capabilities: CapabilitySet,
    pub platform: Platform,
    pub build_id: String,
}

impl ClientHello {
    pub fn new(
        versions: VersionRange,
        capabilities: CapabilitySet,
        platform: Platform,
        build_id: impl Into<String>,
    ) -> Result<Self> {
        let versions = VersionRange::new(versions.min, versions.max)?;
        let build_id = build_id.into();
        validate_build_id(&build_id)?;
        Ok(Self {
            versions,
            capabilities,
            platform,
            build_id,
        })
    }

    pub fn encode(&self) -> Result<Bytes> {
        VersionRange::new(self.versions.min, self.versions.max)?;
        validate_build_id(&self.build_id)?;
        encode_hello(&EncodedClientHello {
            versions: [
                [self.versions.min.major, self.versions.min.minor],
                [self.versions.max.major, self.versions.max.minor],
            ],
            capabilities: self.capabilities.bits(),
            platform: self.platform.to_wire(),
            build_id: &self.build_id,
        })
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let encoded: EncodedClientHello<'_> = decode_hello(payload)?;
        let [[min_major, min_minor], [max_major, max_minor]] = encoded.versions;
        let versions = VersionRange::new(
            ProtocolVersion {
                major: min_major,
                minor: min_minor,
            },
            ProtocolVersion {
                major: max_major,
                minor: max_minor,
            },
        )?;
        validate_build_id(encoded.build_id)?;
        Ok(Self {
            versions,
            capabilities: CapabilitySet::from_bits_retain(encoded.capabilities),
            platform: Platform::from_wire(encoded.platform),
            build_id: encoded.build_id.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHello {
    pub version: ProtocolVersion,
    pub capabilities: CapabilitySet,
    pub platform: Platform,
    pub build_id: String,
}

impl ServerHello {
    pub fn new(
        version: ProtocolVersion,
        capabilities: CapabilitySet,
        platform: Platform,
        build_id: impl Into<String>,
    ) -> Result<Self> {
        let build_id = build_id.into();
        validate_build_id(&build_id)?;
        Ok(Self {
            version,
            capabilities,
            platform,
            build_id,
        })
    }

    pub fn encode(&self) -> Result<Bytes> {
        validate_build_id(&self.build_id)?;
        encode_hello(&EncodedServerHello {
            version: [self.version.major, self.version.minor],
            capabilities: self.capabilities.bits(),
            platform: self.platform.to_wire(),
            build_id: &self.build_id,
        })
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let encoded: EncodedServerHello<'_> = decode_hello(payload)?;
        let [major, minor] = encoded.version;
        validate_build_id(encoded.build_id)?;
        Ok(Self {
            version: ProtocolVersion { major, minor },
            capabilities: CapabilitySet::from_bits_retain(encoded.capabilities),
            platform: Platform::from_wire(encoded.platform),
            build_id: encoded.build_id.to_owned(),
        })
    }
}

fn validate_build_id(build_id: &str) -> Result<()> {
    if build_id.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "build_id",
            reason: "build identifier is empty",
        });
    }
    if build_id.len() > MAX_BUILD_ID_BYTES {
        return Err(ProtocolError::InvalidField {
            field: "build_id",
            reason: "build identifier exceeds maximum length",
        });
    }
    Ok(())
}

fn encode_hello(hello: &impl Serialize) -> Result<Bytes> {
    let mut buffer = [0; MAX_HELLO_BYTES];
    let bytes = postcard::to_slice(hello, &mut buffer)
        .map_err(|_| ProtocolError::InvalidMessage("cannot encode hello"))?;
    Ok(Bytes::copy_from_slice(bytes))
}

fn decode_hello<'a, T: Deserialize<'a>>(payload: &'a [u8]) -> Result<T> {
    if payload.len() > MAX_HELLO_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            len: payload.len(),
            max: MAX_HELLO_BYTES,
        });
    }
    let (hello, tail) = postcard::take_from_bytes(payload)
        .map_err(|_| ProtocolError::InvalidMessage("invalid hello"))?;
    if !tail.is_empty() {
        return Err(ProtocolError::InvalidMessage("trailing hello data"));
    }
    Ok(hello)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities() -> CapabilitySet {
        CapabilitySet::ATOMIC_REPLACE
            | CapabilitySet::STAGED_WRITE
            | CapabilitySet::BLAKE3
            | CapabilitySet::MULTIPLEXING
            | CapabilitySet::RAW_PATHS
    }

    #[test]
    fn version_negotiation_selects_highest_overlap() {
        let client = VersionRange::new(
            ProtocolVersion { major: 3, minor: 0 },
            ProtocolVersion { major: 3, minor: 4 },
        )
        .unwrap();
        let server = VersionRange::new(
            ProtocolVersion { major: 3, minor: 1 },
            ProtocolVersion { major: 3, minor: 2 },
        )
        .unwrap();
        assert_eq!(
            negotiate_version(client, server).unwrap(),
            ProtocolVersion { major: 3, minor: 2 }
        );
    }

    #[test]
    fn version_negotiation_rejects_disjoint_ranges() {
        let client = VersionRange::exact(PROTOCOL_V5);
        let server = VersionRange::exact(ProtocolVersion {
            major: 3,
            minor: 13,
        });
        let error = negotiate_version(client, server).unwrap_err();
        assert!(matches!(error, ProtocolError::NoCompatibleVersion { .. }));
        assert_eq!(
            error.to_string(),
            format!("SSH peers require matching sy protocol versions; update the remote sy binary (client {PROTOCOL_V5}, server 3.13)")
        );
    }

    #[test]
    fn current_wire_contract_rejects_earlier_versions() {
        assert_eq!(SUPPORTED_VERSIONS, VersionRange::exact(PROTOCOL_V5));
        assert_eq!(
            negotiate_version(SUPPORTED_VERSIONS, SUPPORTED_VERSIONS).unwrap(),
            PROTOCOL_V5
        );
        let v3 = (0..=13).map(|minor| ProtocolVersion { major: 3, minor });
        for previous in v3.chain((0..=3).map(|minor| ProtocolVersion { major: 4, minor })) {
            let previous = VersionRange::exact(previous);
            for (client, server) in [
                (previous, SUPPORTED_VERSIONS),
                (SUPPORTED_VERSIONS, previous),
            ] {
                assert!(matches!(
                    negotiate_version(client, server),
                    Err(ProtocolError::NoCompatibleVersion { .. })
                ));
            }
        }
    }

    #[test]
    fn client_hello_round_trip_includes_client_platform() {
        let hello = ClientHello::new(
            VersionRange::exact(PROTOCOL_V5),
            capabilities(),
            Platform {
                os: PlatformOs::Macos,
                arch: PlatformArch::Aarch64,
            },
            "0.5.0-test",
        )
        .unwrap();
        let decoded = ClientHello::decode(&hello.encode().unwrap()).unwrap();
        assert_eq!(decoded, hello);
    }

    #[test]
    fn server_hello_round_trip() {
        let hello = ServerHello::new(
            PROTOCOL_V5,
            capabilities(),
            Platform {
                os: PlatformOs::Linux,
                arch: PlatformArch::Aarch64,
            },
            "0.5.0-test",
        )
        .unwrap();
        let decoded = ServerHello::decode(&hello.encode().unwrap()).unwrap();
        assert_eq!(decoded, hello);
    }

    #[test]
    fn decode_rejects_truncation_and_trailing_data() {
        let hello = ClientHello::new(
            VersionRange::exact(PROTOCOL_V5),
            capabilities(),
            Platform::current(),
            "build",
        )
        .unwrap();
        let server =
            ServerHello::new(PROTOCOL_V5, capabilities(), Platform::current(), "build").unwrap();
        for (client, encoded) in [
            (true, hello.encode().unwrap()),
            (false, server.encode().unwrap()),
        ] {
            let decode = |payload: &[u8]| {
                if client {
                    ClientHello::decode(payload).map(|_| ())
                } else {
                    ServerHello::decode(payload).map(|_| ())
                }
            };
            for len in 0..encoded.len() {
                assert!(decode(&encoded[..len]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(decode(&trailing).is_err());
        }
    }

    #[test]
    fn hellos_use_the_typed_postcard_schema() {
        let platform = Platform {
            os: PlatformOs::Linux,
            arch: PlatformArch::Aarch64,
        };
        // Keep the wire-layout fixture independent of the production version.
        let version = ProtocolVersion {
            major: 4,
            minor: 12,
        };
        let client = ClientHello::new(
            VersionRange::exact(version),
            capabilities(),
            platform,
            "build",
        )
        .unwrap();
        let client_payload = postcard::to_allocvec(&(
            [[4_u16, 12], [4_u16, 12]],
            capabilities().bits(),
            [1_u8, 2],
            "build",
        ))
        .unwrap();
        assert_eq!(client.encode().unwrap().as_ref(), client_payload);
        assert_eq!(ClientHello::decode(&client_payload).unwrap(), client);

        let server = ServerHello::new(version, capabilities(), platform, "build").unwrap();
        let server_payload =
            postcard::to_allocvec(&([4_u16, 12], capabilities().bits(), [1_u8, 2], "build"))
                .unwrap();
        assert_eq!(server.encode().unwrap().as_ref(), server_payload);
        assert_eq!(ServerHello::decode(&server_payload).unwrap(), server);
    }

    #[test]
    fn hello_primitive_extremes_fit_the_derived_field_budget() {
        let version = ProtocolVersion {
            major: u16::MAX,
            minor: u16::MAX,
        };
        let platform = Platform {
            os: PlatformOs::Other(255),
            arch: PlatformArch::Other(255),
        };
        let build = "é".repeat(64);
        let capabilities = CapabilitySet::from_bits_retain(u64::MAX);
        let client =
            ClientHello::new(VersionRange::exact(version), capabilities, platform, &build).unwrap();
        let server = ServerHello::new(version, capabilities, platform, &build).unwrap();
        let client_payload = client.encode().unwrap();
        let server_payload = server.encode().unwrap();
        assert_eq!(client_payload.len(), 154);
        assert_eq!(server_payload.len(), 148);
        assert_eq!(ClientHello::decode(&client_payload).unwrap(), client);
        assert_eq!(ServerHello::decode(&server_payload).unwrap(), server);
    }

    #[test]
    fn hello_payloads_are_bounded_before_deserialization() {
        let oversized = vec![0; 155];
        for result in [
            ClientHello::decode(&oversized).map(|_| ()),
            ServerHello::decode(&oversized).map(|_| ()),
        ] {
            assert!(matches!(
                result,
                Err(ProtocolError::PayloadTooLarge { len: 155, max: 154 })
            ));
        }
    }

    #[test]
    fn build_fields_and_varints_are_validated_without_owned_decoding() {
        for client in [true, false] {
            let encode = |build: &str| {
                if client {
                    postcard::to_allocvec(&([[4_u16, 0]; 2], 0_u64, [1_u8, 2], build)).unwrap()
                } else {
                    postcard::to_allocvec(&([4_u16, 0], 0_u64, [1_u8, 2], build)).unwrap()
                }
            };
            let decode = |payload: &[u8]| {
                if client {
                    ClientHello::decode(payload).map(|_| ())
                } else {
                    ServerHello::decode(payload).map(|_| ())
                }
            };
            for build in [String::new(), "x".repeat(129)] {
                assert!(matches!(
                    decode(&encode(&build)),
                    Err(ProtocolError::InvalidField {
                        field: "build_id",
                        ..
                    })
                ));
            }
            let mut invalid_utf8 = encode("x");
            *invalid_utf8.last_mut().unwrap() = 255;
            assert!(decode(&invalid_utf8).is_err());

            let mut huge_length = encode("");
            assert_eq!(huge_length.pop(), Some(0));
            huge_length.extend(postcard::to_allocvec(&u64::MAX).unwrap());
            assert!(decode(&huge_length).is_err());

            let valid = encode("build");
            let mut overflow = postcard::to_allocvec(&u32::MAX).unwrap();
            overflow.extend_from_slice(&valid[1..]);
            assert!(decode(&overflow).is_err());
        }
    }

    #[test]
    fn invalid_version_ranges_are_never_emitted() {
        let invalid = VersionRange {
            min: ProtocolVersion { major: 4, minor: 1 },
            max: ProtocolVersion { major: 4, minor: 0 },
        };
        assert!(ClientHello::new(invalid, capabilities(), Platform::current(), "build").is_err());
        let mut client = ClientHello::new(
            SUPPORTED_VERSIONS,
            capabilities(),
            Platform::current(),
            "build",
        )
        .unwrap();
        client.versions = invalid;
        assert!(client.encode().is_err());
        let payload =
            postcard::to_allocvec(&([[4_u16, 1], [4_u16, 0]], 0_u64, [1_u8, 2], "build")).unwrap();
        assert!(matches!(
            ClientHello::decode(&payload),
            Err(ProtocolError::InvalidField {
                field: "version_range",
                ..
            })
        ));
    }

    #[test]
    fn previous_fixed_width_hellos_cannot_negotiate_the_supported_schema() {
        for (major, minor) in [(3_u16, 13_u16), (4, 0)] {
            let version = [major.to_be_bytes(), minor.to_be_bytes()].concat();
            let mut server = version.clone();
            server.extend_from_slice(&0_u64.to_be_bytes());
            server.extend_from_slice(&[1, 2, 0, 1, b'x']);
            let mut client = version;
            client.extend_from_slice(&server);
            if let Ok(client) = ClientHello::decode(&client) {
                // Byte layouts can overlap; decoded versions still must pass
                // the exact-schema gate before any operand is interpreted.
                assert!(negotiate_version(client.versions, SUPPORTED_VERSIONS).is_err());
            }
            if let Ok(server) = ServerHello::decode(&server) {
                assert!(
                    negotiate_version(VersionRange::exact(server.version), SUPPORTED_VERSIONS)
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn unknown_capability_bits_are_forward_compatible() {
        let capabilities = CapabilitySet::from_bits_retain(1_u64 << 63);
        let hello =
            ServerHello::new(PROTOCOL_V5, capabilities, Platform::current(), "future").unwrap();
        let decoded = ServerHello::decode(&hello.encode().unwrap()).unwrap();
        assert_eq!(decoded.capabilities.bits(), 1_u64 << 63);
    }
}

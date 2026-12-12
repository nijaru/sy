use super::{ProtocolError, Result};
use bitflags::bitflags;
use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const HEADER_LEN: usize = 12;
pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId(u32);

impl StreamId {
    pub const CONTROL: Self = Self(0);
    pub const fn new(value: u32) -> Self {
        Self(value)
    }
    pub const fn get(self) -> u32 {
        self.0
    }
    pub const fn is_control(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    ClientHello = 1,
    ServerHello = 2,
    SessionOpen = 3,
    SessionReady = 4,
    Entry = 5,
    EntryEnd = 6,
    SignatureRequest = 7,
    SignatureBatch = 8,
    SignatureEnd = 9,
    FileBegin = 10,
    Data = 11,
    DeltaCopy = 12,
    FileEnd = 13,
    Metadata = 14,
    Ack = 15,
    Error = 16,
    Cancel = 17,
    Ping = 18,
    Pong = 19,
    ScanRequest = 20,
    Mutation = 21,
    HashRequest = 22,
    HashResult = 23,
    FileFetchRequest = 24,
    XattrRequest = 25,
    XattrResult = 26,
    AclRequest = 27,
    AclResult = 28,
    BsdFlagsRequest = 29,
    BsdFlagsResult = 30,
    /// Staged preservation on a file-transfer stream: the complete xattr set
    /// to apply before commit. Present frames replace; absent frames leave
    /// staging untouched.
    FileXattrs = 31,
    /// Staged preservation on a file-transfer stream: the complete exacl-unified
    /// ACL text to apply before commit (empty text clears).
    FileAcls = 32,
    /// Acquire an initially absent destination root for a chosen Create target.
    AcquireRoot = 33,
    GroupOpen = 34,
    GroupMember = 35,
    GroupMembersEnd = 36,
    GroupStep = 37,
    GroupResult = 38,
    /// Read-only pull source ignore query; uses FINAL only.
    SourceIgnoreRequest = 39,
    /// Protection decision; uses FINAL|ACK_REQUIRED, then empty unflagged Ack.
    SourceIgnoreResult = 40,
    /// Read-only PULL; uploaded signatures never grant mutation authority.
    DeltaFetchRequest = 41,
    /// Return one consumed PULL signature batch reservation on stream zero.
    SignatureCredit = 42,
    /// Read-only per-parent destination qualification, including pending roots.
    NamespaceRequest = 43,
    NamespaceResult = 44,
    /// Verified private capture; no destination name has been published.
    FileReady = 45,
    /// Publish the prepared file on its existing stream; empty flags/payload.
    FilePublish = 46,
    /// Actual SOURCE metadata, from the same held input as subsequent bytes.
    FileMetadata = 47,
    /// Abort a ready private DEST stage on its admitted stream.
    FileAbort = 48,
    /// DEST cleanup completed; empty flags and payload.
    FileAborted = 49,
    /// Adopt the ready private creator for bounded group publication on this stream.
    FileGroup = 50,
    /// Pathless SOURCE metadata or copied destination root lifecycle operation.
    CopiedRoot = 51,
    SpecialEntry = 52,
    PrunedEntry = 53,
    /// Original directory profiles at the end of a negotiated OLD scan.
    ScanProfiles = 54,
    FetchPage = 55,
    FetchPageResult = 56,
    FetchDirectoryPage = 57,
    PublishPage = 58,
    PublishPageResult = 59,
}

impl TryFrom<u8> for FrameKind {
    type Error = ProtocolError;
    fn try_from(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::ClientHello),
            2 => Ok(Self::ServerHello),
            3 => Ok(Self::SessionOpen),
            4 => Ok(Self::SessionReady),
            5 => Ok(Self::Entry),
            6 => Ok(Self::EntryEnd),
            7 => Ok(Self::SignatureRequest),
            8 => Ok(Self::SignatureBatch),
            9 => Ok(Self::SignatureEnd),
            10 => Ok(Self::FileBegin),
            11 => Ok(Self::Data),
            12 => Ok(Self::DeltaCopy),
            13 => Ok(Self::FileEnd),
            14 => Ok(Self::Metadata),
            15 => Ok(Self::Ack),
            16 => Ok(Self::Error),
            17 => Ok(Self::Cancel),
            18 => Ok(Self::Ping),
            19 => Ok(Self::Pong),
            20 => Ok(Self::ScanRequest),
            21 => Ok(Self::Mutation),
            22 => Ok(Self::HashRequest),
            23 => Ok(Self::HashResult),
            24 => Ok(Self::FileFetchRequest),
            25 => Ok(Self::XattrRequest),
            26 => Ok(Self::XattrResult),
            27 => Ok(Self::AclRequest),
            28 => Ok(Self::AclResult),
            29 => Ok(Self::BsdFlagsRequest),
            30 => Ok(Self::BsdFlagsResult),
            31 => Ok(Self::FileXattrs),
            32 => Ok(Self::FileAcls),
            33 => Ok(Self::AcquireRoot),
            34 => Ok(Self::GroupOpen),
            35 => Ok(Self::GroupMember),
            36 => Ok(Self::GroupMembersEnd),
            37 => Ok(Self::GroupStep),
            38 => Ok(Self::GroupResult),
            39 => Ok(Self::SourceIgnoreRequest),
            40 => Ok(Self::SourceIgnoreResult),
            41 => Ok(Self::DeltaFetchRequest),
            42 => Ok(Self::SignatureCredit),
            43 => Ok(Self::NamespaceRequest),
            44 => Ok(Self::NamespaceResult),
            45 => Ok(Self::FileReady),
            46 => Ok(Self::FilePublish),
            47 => Ok(Self::FileMetadata),
            48 => Ok(Self::FileAbort),
            49 => Ok(Self::FileAborted),
            50 => Ok(Self::FileGroup),
            51 => Ok(Self::CopiedRoot),
            52 => Ok(Self::SpecialEntry),
            53 => Ok(Self::PrunedEntry),
            54 => Ok(Self::ScanProfiles),
            55 => Ok(Self::FetchPage),
            56 => Ok(Self::FetchPageResult),
            57 => Ok(Self::FetchDirectoryPage),
            58 => Ok(Self::PublishPage),
            59 => Ok(Self::PublishPageResult),
            other => Err(ProtocolError::UnknownFrameKind(other)),
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FrameFlags: u8 {
        const COMPRESSED = 1 << 0;
        const FINAL = 1 << 1;
        const ACK_REQUIRED = 1 << 2;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    kind: FrameKind,
    flags: FrameFlags,
    stream_id: StreamId,
    payload: Bytes,
}

impl Frame {
    pub fn new(
        kind: FrameKind,
        flags: FrameFlags,
        stream_id: StreamId,
        payload: impl Into<Bytes>,
    ) -> Result<Self> {
        let payload = payload.into();
        validate_payload_len(payload.len())?;
        Ok(Self {
            kind,
            flags,
            stream_id,
            payload,
        })
    }
    pub fn control(kind: FrameKind, payload: impl Into<Bytes>) -> Result<Self> {
        Self::new(kind, FrameFlags::empty(), StreamId::CONTROL, payload)
    }
    pub const fn kind(&self) -> FrameKind {
        self.kind
    }
    pub const fn flags(&self) -> FrameFlags {
        self.flags
    }
    pub const fn stream_id(&self) -> StreamId {
        self.stream_id
    }
    pub fn payload(&self) -> &Bytes {
        &self.payload
    }
    pub fn into_payload(self) -> Bytes {
        self.payload
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    pub(crate) payload_len: usize,
    pub(crate) kind: FrameKind,
    pub(crate) flags: FrameFlags,
    pub(crate) stream_id: StreamId,
}

impl FrameHeader {
    fn decode(bytes: [u8; HEADER_LEN]) -> Result<Self> {
        let payload_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let payload_len = usize::try_from(payload_len)
            .map_err(|_| ProtocolError::InvalidMessage("payload length does not fit usize"))?;
        validate_payload_len(payload_len)?;
        let kind = FrameKind::try_from(bytes[4])?;
        let flags =
            FrameFlags::from_bits(bytes[5]).ok_or(ProtocolError::UnknownFrameFlags(bytes[5]))?;
        let reserved = u16::from_be_bytes([bytes[6], bytes[7]]);
        if reserved != 0 {
            return Err(ProtocolError::NonZeroReserved(reserved));
        }
        let stream_id = StreamId::new(u32::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11],
        ]));
        Self {
            payload_len,
            kind,
            flags,
            stream_id,
        }
        .validate()
    }
    fn encode(self) -> Result<[u8; HEADER_LEN]> {
        validate_payload_len(self.payload_len)?;
        let payload_len = u32::try_from(self.payload_len)
            .map_err(|_| ProtocolError::InvalidMessage("payload length exceeds u32"))?;
        let mut header = [0_u8; HEADER_LEN];
        header[0..4].copy_from_slice(&payload_len.to_be_bytes());
        header[4] = self.kind as u8;
        header[5] = self.flags.bits();
        header[8..12].copy_from_slice(&self.stream_id.get().to_be_bytes());
        Ok(header)
    }
}

fn validate_payload_len(len: usize) -> Result<()> {
    if len > MAX_FRAME_PAYLOAD {
        return Err(ProtocolError::PayloadTooLarge {
            len,
            max: MAX_FRAME_PAYLOAD,
        });
    }
    Ok(())
}

/// Result of reading a frame, distinguishing a clean end of stream at a
/// frame boundary from truncation in the middle of a frame.
#[derive(Debug)]
pub enum ReadFrame {
    /// A complete frame was read.
    Frame(Frame),
    /// The reader reached end of stream exactly between two frames: no
    /// protocol bytes were lost. A peer closing stdin/stdout after its
    /// last acknowledgement must not be reported as a transport failure.
    CleanEof,
}

pub async fn read_frame<R>(reader: &mut R) -> Result<Frame>
where
    R: AsyncRead + Unpin,
{
    match read_frame_or_eof(reader).await? {
        ReadFrame::Frame(frame) => Ok(frame),
        ReadFrame::CleanEof => Err(ProtocolError::CleanEof),
    }
}

/// Read one frame, reporting a clean end of stream instead of an I/O error
/// when the transport closes exactly at a frame boundary. Mid-frame EOF
/// remains an `Io(UnexpectedEof)` error: bytes were promised by a header and
/// never delivered.
pub async fn read_frame_or_eof<R>(reader: &mut R) -> Result<ReadFrame>
where
    R: AsyncRead + Unpin,
{
    match read_frame_header(reader).await? {
        Some(header) => Ok(ReadFrame::Frame(header.read_body(reader).await?)),
        None => Ok(ReadFrame::CleanEof),
    }
}

pub(crate) async fn read_frame_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<FrameHeader>> {
    let mut header = [0_u8; HEADER_LEN];
    match read_exact_or_eof(reader, &mut header).await? {
        EofAt::Clean => return Ok(None),
        EofAt::Byte(byte) => {
            let error = std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("connection closed mid-header after {byte} of {HEADER_LEN} bytes"),
            );
            return Err(ProtocolError::Io(error));
        }
        EofAt::Complete => {}
    }
    FrameHeader::decode(header).map(Some)
}

impl FrameHeader {
    pub(crate) async fn read_body<R: AsyncRead + Unpin>(self, reader: &mut R) -> Result<Frame> {
        let mut payload = vec![0_u8; self.payload_len];
        reader.read_exact(&mut payload).await?;
        Frame::new(self.kind, self.flags, self.stream_id, Bytes::from(payload))
    }

    pub(crate) async fn discard_body<R: AsyncRead + Unpin>(self, reader: &mut R) -> Result<()> {
        let mut remaining = self.payload_len;
        let mut buffer = [0; 8192];
        while remaining != 0 {
            let chunk = remaining.min(buffer.len());
            reader.read_exact(&mut buffer[..chunk]).await?;
            remaining -= chunk;
        }
        Ok(())
    }

    fn validate(self) -> Result<Self> {
        use FrameKind::*;
        let allowed = match self.kind {
            Data => FrameFlags::COMPRESSED,
            EntryEnd | SignatureEnd => FrameFlags::ACK_REQUIRED,
            Error | SourceIgnoreRequest | NamespaceRequest => FrameFlags::FINAL,
            FileEnd | Metadata | Mutation | HashRequest | HashResult | XattrRequest
            | XattrResult | AclRequest | AclResult | BsdFlagsRequest | BsdFlagsResult
            | SourceIgnoreResult | NamespaceResult | CopiedRoot | AcquireRoot => {
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED
            }
            _ => FrameFlags::empty(),
        };
        if !allowed.contains(self.flags) || (self.stream_id.is_control() && !self.flags.is_empty())
        {
            return Err(ProtocolError::InvalidMessage(
                "flags are invalid for frame kind or stream",
            ));
        }
        if self.kind == SignatureCredit && !self.stream_id.is_control() {
            return Err(ProtocolError::InvalidMessage(
                "signature credit requires the control stream",
            ));
        }
        if self.kind == SignatureBatch {
            super::SignatureBatch::record_count(self.payload_len)?;
        }
        let max = match self.kind {
            ClientHello | ServerHello => super::handshake::MAX_HELLO_BYTES,
            SessionOpen | SessionReady => super::session::MAX_SESSION_BYTES,
            Entry => super::entry::MAX_ENTRY_CONTROL_BYTES,
            SpecialEntry | PrunedEntry => super::scan::MAX_SPECIAL_ENTRY_BYTES,
            SignatureRequest => super::signature::MAX_SIGNATURE_REQUEST_BYTES,
            SignatureBatch => super::signature::MAX_SIGNATURE_BATCH_BYTES,
            SignatureEnd => super::signature::MAX_SIGNATURE_END_BYTES,
            FileBegin => super::transfer::MAX_FILE_BEGIN_BYTES,
            Data => super::MAX_TRANSFER_DATA_SIZE,
            DeltaCopy => super::transfer::MAX_DELTA_COPY_BYTES,
            FileEnd => super::transfer::MAX_FILE_END_BYTES,
            ScanRequest => super::scan::MAX_SCAN_BYTES,
            ScanProfiles => super::scan::MAX_SCAN_PROFILE_BYTES,
            Mutation => super::mutation::MAX_MUTATION_CONTROL_BYTES,
            HashRequest => super::hash::MAX_HASH_REQUEST_BYTES,
            HashResult => super::hash::MAX_HASH_RESULT_BYTES,
            FileFetchRequest => super::fetch::MAX_FILE_FETCH_BYTES,
            FetchPage | FetchDirectoryPage => super::fetch_page::MAX_REQUEST,
            FetchPageResult => super::fetch_page::MAX_RESPONSE,
            PublishPage => super::fetch_page::MAX_PUBLISH,
            PublishPageResult => super::fetch_page::MAX_RECEIPT,
            DeltaFetchRequest => super::fetch::MAX_DELTA_FETCH_BYTES,
            XattrRequest | AclRequest | BsdFlagsRequest => {
                super::source_metadata::MAX_SOURCE_METADATA_BYTES
            }
            AcquireRoot => super::MAX_WIRE_PATH_BYTES,
            XattrResult | FileXattrs => super::xattr::MAX_XATTR_CONTROL_BYTES,
            AclResult | FileAcls => super::acl::MAX_ACL_CONTROL_BYTES,
            BsdFlagsResult => super::bsdflags::MAX_FLAGS_CONTROL_BYTES,
            GroupOpen => super::group::MAX_GROUP_OPEN_BYTES,
            GroupMember => super::WireGroupMember::MAX_ENCODED_BYTES,
            GroupMembersEnd => super::group::MAX_GROUP_SEAL_BYTES,
            GroupStep => super::group::MAX_GROUP_STEP_BYTES,
            GroupResult => super::group::MAX_GROUP_RESULT_BYTES,
            SourceIgnoreRequest => super::source_ignore::MAX_SOURCE_IGNORE_BYTES,
            SourceIgnoreResult => 1,
            NamespaceRequest => super::namespace::MAX_NAMESPACE_REQUEST_BYTES,
            NamespaceResult => super::namespace::MAX_NAMESPACE_RESULT_BYTES,
            FileMetadata => super::file_metadata::MAX_FILE_METADATA_BYTES,
            CopiedRoot => super::copied_root::MAX_COPIED_ROOT_BYTES,
            EntryEnd | Cancel | SignatureCredit | FileReady | FilePublish | FileAbort
            | FileAborted | FileGroup => 0,
            // Metadata and Ack also carry the directory and metadata-capture
            // messages. Control ping/pong has historically echoed arbitrary bytes.
            Metadata | Ack | Error | Ping | Pong => MAX_FRAME_PAYLOAD,
        };
        if self.payload_len > max {
            return Err(ProtocolError::PayloadTooLarge {
                len: self.payload_len,
                max,
            });
        }
        Ok(self)
    }
}

/// How much of a fixed-length read completed before the stream ended.
enum EofAt {
    Clean,
    Byte(usize),
    Complete,
}

async fn read_exact_or_eof<R>(reader: &mut R, buf: &mut [u8]) -> Result<EofAt>
where
    R: AsyncRead + Unpin,
{
    // An empty read buffer cannot distinguish clean from truncated EOF;
    // callers with zero-length headers do not exist in this protocol.
    debug_assert!(!buf.is_empty());
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            return Ok(if filled == 0 {
                EofAt::Clean
            } else {
                EofAt::Byte(filled)
            });
        }
        filled += n;
    }
    Ok(EofAt::Complete)
}

pub async fn write_frame<W>(writer: &mut W, frame: &Frame) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let header = FrameHeader {
        payload_len: frame.payload.len(),
        kind: frame.kind,
        flags: frame.flags,
        stream_id: frame.stream_id,
    }
    .encode()?;
    writer.write_all(&header).await?;
    writer.write_all(&frame.payload).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[tokio::test]
    async fn frame_round_trip() {
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        let frame = Frame::new(
            FrameKind::Data,
            FrameFlags::COMPRESSED,
            StreamId::new(42),
            Bytes::from_static(b"payload"),
        )
        .unwrap();
        write_frame(&mut writer, &frame).await.unwrap();
        let decoded = read_frame(&mut reader).await.unwrap();
        assert_eq!(decoded, frame);
    }

    #[tokio::test]
    async fn rejects_oversized_payload_before_reading_body() {
        let (mut writer, mut reader) = tokio::io::duplex(HEADER_LEN);
        let mut header = [0_u8; HEADER_LEN];
        let len = u32::try_from(MAX_FRAME_PAYLOAD + 1).unwrap();
        header[0..4].copy_from_slice(&len.to_be_bytes());
        header[4] = FrameKind::Data as u8;
        writer.write_all(&header).await.unwrap();
        let error = read_frame(&mut reader).await.unwrap_err();
        assert!(matches!(error, ProtocolError::PayloadTooLarge { .. }));
    }

    #[tokio::test]
    async fn kind_specific_payload_and_flag_limits_are_checked_at_the_header() {
        for (kind, len, flags) in [
            (
                FrameKind::Data,
                super::super::MAX_TRANSFER_DATA_SIZE + 1,
                FrameFlags::empty(),
            ),
            (FrameKind::FilePublish, 1, FrameFlags::empty()),
            (FrameKind::Data, 1, FrameFlags::ACK_REQUIRED),
        ] {
            let (mut writer, mut reader) = tokio::io::duplex(HEADER_LEN);
            let header = FrameHeader {
                payload_len: len,
                kind,
                flags,
                stream_id: StreamId::new(1),
            };
            writer.write_all(&header.encode().unwrap()).await.unwrap();
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(1), read_frame(&mut reader))
                    .await
                    .unwrap();
            assert!(matches!(
                result,
                Err(ProtocolError::PayloadTooLarge { .. } | ProtocolError::InvalidMessage(_))
            ));
        }
    }

    #[test]
    fn rejects_unknown_kind_flags_and_reserved_bits() {
        let mut header = [0_u8; HEADER_LEN];
        header[4] = u8::MAX;
        assert!(matches!(
            FrameHeader::decode(header),
            Err(ProtocolError::UnknownFrameKind(u8::MAX))
        ));
        header[4] = FrameKind::Data as u8;
        header[5] = 0x80;
        assert!(matches!(
            FrameHeader::decode(header),
            Err(ProtocolError::UnknownFrameFlags(0x80))
        ));
        header[5] = 0;
        header[6..8].copy_from_slice(&1_u16.to_be_bytes());
        assert!(matches!(
            FrameHeader::decode(header),
            Err(ProtocolError::NonZeroReserved(1))
        ));
    }

    #[test]
    fn constructor_rejects_oversized_payload() {
        let payload = vec![0_u8; MAX_FRAME_PAYLOAD + 1];
        assert!(matches!(
            Frame::control(FrameKind::Data, payload),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn session_control_kinds_are_reserved_before_data_plane() {
        assert_eq!(FrameKind::SessionOpen as u8, 3);
        assert_eq!(FrameKind::SessionReady as u8, 4);
        assert_eq!(FrameKind::Entry as u8, 5);
        assert_eq!(FrameKind::ScanRequest as u8, 20);
        assert_eq!(FrameKind::Mutation as u8, 21);
        assert_eq!(FrameKind::HashRequest as u8, 22);
        assert_eq!(FrameKind::HashResult as u8, 23);
        assert_eq!(FrameKind::XattrRequest as u8, 25);
        assert_eq!(FrameKind::XattrResult as u8, 26);
        assert_eq!(FrameKind::AclRequest as u8, 27);
        assert_eq!(FrameKind::AclResult as u8, 28);
        assert_eq!(FrameKind::BsdFlagsRequest as u8, 29);
        assert_eq!(FrameKind::BsdFlagsResult as u8, 30);
    }

    #[test]
    fn source_ignore_kinds_decode_in_bounded_frame_headers() {
        for (kind, value, flags) in [
            (FrameKind::SourceIgnoreRequest, 39, FrameFlags::FINAL),
            (
                FrameKind::SourceIgnoreResult,
                40,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            ),
        ] {
            assert_eq!(kind as u8, value);
            let header = FrameHeader {
                payload_len: 1,
                kind,
                flags,
                stream_id: StreamId::new(1),
            };
            assert_eq!(
                FrameHeader::decode(header.encode().unwrap()).unwrap(),
                header
            );
        }
    }

    proptest! {
        #[test]
        fn arbitrary_headers_never_panic(header in any::<[u8; HEADER_LEN]>()) { let _ = FrameHeader::decode(header); }
    }
}

#[tokio::test]
async fn clean_eof_between_frames_is_reported_as_clean_eof() {
    let (mut writer, mut reader) = tokio::io::duplex(64);
    let frame = Frame::new(
        FrameKind::Data,
        FrameFlags::empty(),
        StreamId::CONTROL,
        Bytes::from_static(b"x"),
    )
    .unwrap();
    write_frame(&mut writer, &frame).await.unwrap();
    drop(writer);

    assert!(matches!(
        read_frame_or_eof(&mut reader).await.unwrap(),
        ReadFrame::Frame(_)
    ));
    assert!(matches!(
        read_frame_or_eof(&mut reader).await.unwrap(),
        ReadFrame::CleanEof
    ));
}

#[tokio::test]
async fn eof_mid_header_is_truncation_not_clean_eof() {
    let (mut writer, mut reader) = tokio::io::duplex(HEADER_LEN);
    // Partial header: 5 of HEADER_LEN bytes, then the peer closes.
    writer.write_all(&[0_u8; 5]).await.unwrap();
    drop(writer);
    let error = read_frame_or_eof(&mut reader).await.unwrap_err();
    assert!(
        error.to_string().contains("mid-header"),
        "mid-header EOF must be a loud truncation error, got: {error}"
    );
}

#[tokio::test]
async fn eof_mid_payload_is_truncation_not_clean_eof() {
    let (mut writer, mut reader) = tokio::io::duplex(HEADER_LEN + 8);
    let frame = Frame::new(
        FrameKind::Data,
        FrameFlags::empty(),
        StreamId::CONTROL,
        Bytes::from_static(b"eight-bytes-payload!"),
    )
    .unwrap();
    // Write the full header but only part of the promised payload before
    // closing: the header says 19 payload bytes, only 8 ever arrive.
    let header = FrameHeader {
        payload_len: frame.payload.len(),
        kind: frame.kind,
        flags: frame.flags,
        stream_id: frame.stream_id,
    }
    .encode()
    .unwrap();
    writer.write_all(&header).await.unwrap();
    writer.write_all(&frame.payload[..8]).await.unwrap();
    drop(writer);
    let error = read_frame_or_eof(&mut reader).await.unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("I/O"),
        "mid-payload EOF must surface as an I/O truncation error, got: {text}"
    );
}

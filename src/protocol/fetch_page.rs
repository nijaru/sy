//! A page is one stream. Requests are u16-length-prefixed scalar fetches.
//! Replies begin with the request digest and contain one record in request
//! order: ordinal, u8 metadata length, metadata, BLAKE3, exact-size literal.
use super::{ProtocolError, Result, WireFetchCompression, WireFileFetchRequest};
use bytes::{BufMut, Bytes, BytesMut};

pub(crate) const FLIGHT: usize = 64;
pub(crate) const RECORDS: usize = 32;
pub(crate) const FILE_BYTES: u64 = 16 * 1024;
pub(crate) const REQUEST_BYTES: usize = 2048;
pub(crate) const MAX_PUBLISH: usize = 32 + RECORDS * (3 + REQUEST_BYTES + 32 + FILE_BYTES as usize);
pub(crate) const MAX_RECEIPT: usize = 32 + RECORDS * 2 + 4096 + 32;
pub(crate) const MAX_REQUEST: usize = RECORDS * (2 + REQUEST_BYTES);
pub(crate) const MAX_RESPONSE: usize =
    32 + RECORDS * (2 + super::file_metadata::MAX_FILE_METADATA_BYTES + 32 + FILE_BYTES as usize);

fn invalid() -> ProtocolError {
    ProtocolError::InvalidMessage("invalid small-file fetch page")
}

fn check(request: &WireFileFetchRequest) -> Result<()> {
    if request.file_size() > FILE_BYTES
        || request.compression() != WireFetchCompression::None
        || request.preserve_flags()
        || request.preserve_acls()
        || request.preserve_xattrs()
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn encode(requests: &[WireFileFetchRequest]) -> Result<Bytes> {
    if !(1..=RECORDS).contains(&requests.len()) {
        return Err(invalid());
    }
    let mut out = BytesMut::new();
    for request in requests {
        check(request)?;
        let bytes = request.encode()?;
        if bytes.len() > REQUEST_BYTES {
            return Err(invalid());
        }
        out.put_u16_le(bytes.len() as u16);
        out.extend_from_slice(&bytes);
    }
    Ok(out.freeze())
}

pub(crate) fn decode(mut bytes: &[u8]) -> Result<Vec<WireFileFetchRequest>> {
    let mut requests = Vec::new();
    if bytes.is_empty() || bytes.len() > MAX_REQUEST {
        return Err(invalid());
    }
    while !bytes.is_empty() {
        if requests.len() == RECORDS {
            return Err(invalid());
        }
        let (len, rest) = bytes.split_first_chunk::<2>().ok_or_else(invalid)?;
        let len = u16::from_le_bytes(*len) as usize;
        if len > REQUEST_BYTES {
            return Err(invalid());
        }
        let (item, rest) = rest.split_at_checked(len).ok_or_else(invalid)?;
        let request = WireFileFetchRequest::decode(item)?;
        check(&request)?;
        requests.push(request);
        bytes = rest;
    }
    Ok(requests)
}

pub(crate) fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = bytes.split_at_checked(n).ok_or_else(invalid)?;
    *bytes = rest;
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_bounds_include_empty_records_and_exclude_extended_preservation() {
        let path = crate::protocol::RelativeWirePath::from_components([b"f".as_slice()]).unwrap();
        let request =
            WireFileFetchRequest::new(path.clone(), 0, [1; 32], WireFetchCompression::None);
        let mut entries = vec![request.clone(); RECORDS];
        let mut encoded = encode(&entries).unwrap().to_vec();
        assert_eq!(decode(&encoded).unwrap(), entries);
        entries.push(request.clone());
        assert!(encode(&entries).is_err());
        encoded.extend_from_slice(&encode(std::slice::from_ref(&request)).unwrap());
        assert!(decode(&encoded).is_err());
        assert!(decode(&[]).is_err());
        assert!(decode(&[1]).is_err());
        assert!(decode(&[2, 0, 1]).is_err());
        assert!(decode(&[255, 255]).is_err());
        assert!(encode(&[request.with_preservation(true, false, false)]).is_err());
        assert!(encode(&[WireFileFetchRequest::new(
            path,
            FILE_BYTES + 1,
            [1; 32],
            WireFetchCompression::None
        )])
        .is_err());
    }
}

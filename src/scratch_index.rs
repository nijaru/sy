//! Run-owned fixed-payload scratch map. A compressed 64-way radix bounds lookup
//! depth and uses one FD. Position-qualified XXH3-128 checksums and owned extent
//! detect ordinary corruption, not adversarial collisions or SOURCE history.
//! Failed writes poison the owner, including after partial in-place updates.
use std::fs::File;
use std::io;
#[cfg(any(not(unix), test))]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;

const DIGIT_BITS: usize = 6;
const LEVELS: usize = 256usize.div_ceil(DIGIT_BITS);
const FANOUT: usize = 1 << DIGIT_BITS;
const BRANCH_HEADER_BYTES: usize = 2 + 32;
const BRANCH_PAYLOAD_BYTES: usize = BRANCH_HEADER_BYTES + FANOUT * 8;
const CHECKSUM_BYTES: usize = 16;
const BRANCH_BYTES: usize = BRANCH_PAYLOAD_BYTES + CHECKSUM_BYTES;
const EMPTY_OFFSET: u64 = u64::MAX;

#[derive(Debug, thiserror::Error)]
enum StateError {
    #[error("scratch index is terminal")]
    Terminal,
    #[error("scratch index extent changed")]
    Extent,
    #[error("scratch index offset outside owned extent")]
    Offset,
    #[error("invalid scratch index node tag: {0}")]
    Tag(u8),
    #[error("scratch index checksum mismatch")]
    Checksum,
    #[error("duplicate scratch index key")]
    Duplicate,
    #[error("invalid scratch index radix depth/prefix")]
    Path,
    #[error("invalid scratch index child locator")]
    Child,
}

fn invalid(error: StateError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[derive(Clone, Copy)]
struct Branch {
    depth: u8,
    prefix: [u8; 32],
    // Match the on-disk representation. An update changes one slot and
    // copies the others unchanged, with no decode/re-encode of the branch.
    slots: [[u8; 8]; FANOUT],
}

impl Branch {
    fn set_child(&mut self, position: usize, offset: Option<u64>) {
        self.slots[position] = offset.unwrap_or(EMPTY_OFFSET).to_le_bytes();
    }
}

#[derive(Clone, Copy)]
struct BranchView<'a> {
    depth: u8,
    prefix: [u8; 32],
    slots: &'a [[u8; 8]; FANOUT],
}

impl BranchView<'_> {
    fn child(self, position: usize) -> Option<u64> {
        let offset = u64::from_le_bytes(self.slots[position]);
        (offset != EMPTY_OFFSET).then_some(offset)
    }

    fn into_owned(self) -> Branch {
        Branch {
            depth: self.depth,
            prefix: self.prefix,
            slots: *self.slots,
        }
    }
}

#[derive(Clone, Copy)]
enum ReadNode<'a, const N: usize> {
    Branch(BranchView<'a>),
    Leaf { key: [u8; 32], state: [u8; N] },
}

impl<const N: usize> ReadNode<'_, N> {
    fn key(&self) -> [u8; 32] {
        match self {
            Self::Branch(branch) => branch.prefix,
            Self::Leaf { key, .. } => *key,
        }
    }

    fn into_owned(self) -> Node<N> {
        match self {
            Self::Branch(branch) => Node::Branch(branch.into_owned()),
            Self::Leaf { key, state } => Node::Leaf { key, state },
        }
    }
}

#[derive(Clone, Copy)]
#[expect(
    clippy::large_enum_variant,
    reason = "bounded routing nodes avoid allocation during lookup and mutation"
)]
enum Node<const N: usize> {
    Branch(Branch),
    Leaf { key: [u8; 32], state: [u8; N] },
}

impl<const N: usize> Node<N> {
    fn key(&self) -> [u8; 32] {
        match self {
            Self::Branch(branch) => branch.prefix,
            Self::Leaf { key, .. } => *key,
        }
    }
}

pub(crate) struct ScratchIndex<const N: usize> {
    pub(crate) file: File,
    resident: Option<Vec<u8>>,
    resident_limit: usize,
    root: Option<u64>,
    end: u64,
    healthy: bool,
}

fn digit(key: &[u8; 32], depth: usize) -> usize {
    let bit = depth * DIGIT_BITS;
    let byte = bit / 8;
    // The last digit contains four key bits followed by two zero padding bits.
    let next = if byte + 1 < key.len() {
        usize::from(key[byte + 1])
    } else {
        0
    };
    let pair = (usize::from(key[byte]) << 8) | next;
    (pair >> (16 - DIGIT_BITS - bit % 8)) & (FANOUT - 1)
}

fn prefix(key: [u8; 32], depth: usize) -> [u8; 32] {
    let mut result = key;
    let bits = (depth * DIGIT_BITS).min(key.len() * 8);
    if !bits.is_multiple_of(8) {
        result[bits / 8] &= 0xff << (8 - bits % 8);
    }
    result[bits.div_ceil(8)..].fill(0);
    result
}

fn checksum(offset: u64, bytes: &[u8]) -> [u8; CHECKSUM_BYTES] {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(b"sy/scratch-index/v1\0");
    hash.update(&offset.to_le_bytes());
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
    hash.digest128().to_le_bytes()
}

impl<const N: usize> ScratchIndex<N> {
    const RECORD_BYTES: usize = 33 + N + CHECKSUM_BYTES;

    pub(crate) fn new() -> io::Result<Self> {
        assert!(Self::RECORD_BYTES <= BRANCH_BYTES);
        Ok(Self {
            file: tempfile::tempfile()?,
            resident: None,
            resident_limit: 0,
            root: None,
            end: 0,
            healthy: true,
        })
    }

    #[cfg(any(unix, test))]
    pub(crate) fn buffer_small_index(&mut self) -> io::Result<()> {
        const LIMIT: usize = 1024 * 1024;
        if self.resident_limit != 0 || self.end > LIMIT as u64 {
            return Ok(());
        }
        self.begin()?;
        let mut bytes = vec![0; self.end as usize];
        #[cfg(unix)]
        self.file.read_exact_at(&mut bytes, 0)?;
        #[cfg(not(unix))]
        {
            self.file.seek(SeekFrom::Start(0))?;
            self.file.read_exact(&mut bytes)?;
        }
        self.resident = Some(bytes);
        self.resident_limit = LIMIT;
        self.healthy = true;
        Ok(())
    }

    fn begin(&mut self) -> io::Result<()> {
        if !self.healthy {
            return Err(invalid(StateError::Terminal));
        }
        self.healthy = false;
        let len = match &self.resident {
            Some(bytes) => bytes.len() as u64,
            None => self.file.metadata()?.len(),
        };
        if len != self.end {
            return Err(invalid(StateError::Extent));
        }
        Ok(())
    }

    fn check_offset(&self, offset: u64, length: usize) -> io::Result<()> {
        if offset
            .checked_add(length as u64)
            .is_none_or(|end| end > self.end)
        {
            return Err(invalid(StateError::Offset));
        }
        Ok(())
    }

    fn read<'a>(
        &mut self,
        offset: u64,
        bytes: &'a mut [u8; BRANCH_BYTES],
    ) -> io::Result<ReadNode<'a, N>> {
        self.check_offset(offset, 1)?;
        // A packed leaf read may include its neighbour. Only the selected
        // record's bounded bytes and checksum participate in decoding.
        let available = (self.end - offset).min(BRANCH_BYTES as u64);
        let read_length = usize::try_from(available).map_err(|_| invalid(StateError::Offset))?;
        if let Some(resident) = &self.resident {
            let start = offset as usize; // The owned extent is resident.
            bytes[..read_length].copy_from_slice(&resident[start..start + read_length]);
        } else {
            #[cfg(unix)]
            self.file.read_exact_at(&mut bytes[..read_length], offset)?;
            #[cfg(not(unix))]
            {
                self.file.seek(SeekFrom::Start(offset))?;
                self.file.read_exact(&mut bytes[..read_length])?;
            }
        }
        let length = match bytes[0] {
            0 => BRANCH_BYTES,
            1 => Self::RECORD_BYTES,
            tag => return Err(invalid(StateError::Tag(tag))),
        };
        self.check_offset(offset, length)?;
        let payload = length - CHECKSUM_BYTES;
        if checksum(offset, &bytes[..payload]) != bytes[payload..length] {
            return Err(invalid(StateError::Checksum));
        }
        if bytes[0] == 1 {
            let mut key = [0; 32];
            key.copy_from_slice(&bytes[1..33]);
            let mut state = [0; N];
            state.copy_from_slice(&bytes[33..payload]);
            return Ok(ReadNode::Leaf { key, state });
        }
        let mut branch = BranchView {
            depth: bytes[1],
            prefix: [0; 32],
            slots: bytes[BRANCH_HEADER_BYTES..payload]
                .as_chunks::<8>()
                .0
                .try_into()
                .map_err(|_| invalid(StateError::Path))?,
        };
        branch
            .prefix
            .copy_from_slice(&bytes[2..BRANCH_HEADER_BYTES]);
        if usize::from(branch.depth) >= LEVELS
            || prefix(branch.prefix, usize::from(branch.depth)) != branch.prefix
        {
            return Err(invalid(StateError::Path));
        }
        let mut count = 0;
        for position in 0..FANOUT {
            if let Some(child) = branch.child(position) {
                self.check_offset(child, Self::RECORD_BYTES.min(BRANCH_BYTES))?;
                let padding = LEVELS * DIGIT_BITS - 256;
                if child == offset
                    || (usize::from(branch.depth) == LEVELS - 1
                        && position & ((1 << padding) - 1) != 0)
                {
                    return Err(invalid(StateError::Child));
                }
                count += 1;
            }
        }
        if count < 2 {
            return Err(invalid(StateError::Child));
        }
        Ok(ReadNode::Branch(branch))
    }

    fn walk(
        &mut self,
        key: [u8; 32],
        mut visit: impl FnMut(u64, BranchView<'_>),
    ) -> io::Result<Option<(u64, Node<N>)>> {
        let mut parent: Option<(u8, [u8; 32])> = None;
        let mut steps = 0;
        let mut cursor = self.root;
        let mut bytes = [0; BRANCH_BYTES];
        while let Some(offset) = cursor {
            let node = self.read(offset, &mut bytes)?;
            if let Some((depth, expected_prefix)) = parent {
                if prefix(node.key(), usize::from(depth)) != expected_prefix
                    || digit(&node.key(), usize::from(depth)) != digit(&key, usize::from(depth))
                    || matches!(node, ReadNode::Branch(branch) if branch.depth <= depth)
                {
                    return Err(invalid(StateError::Path));
                }
            }
            match node {
                ReadNode::Branch(branch)
                    if prefix(key, usize::from(branch.depth)) == branch.prefix =>
                {
                    if steps == LEVELS {
                        return Err(invalid(StateError::Path));
                    }
                    steps += 1;
                    visit(offset, branch);
                    parent = Some((branch.depth, branch.prefix));
                    cursor = branch.child(digit(&key, usize::from(branch.depth)));
                }
                _ => return Ok(Some((offset, node.into_owned()))),
            }
        }
        Ok(None)
    }

    pub(crate) fn get_bytes(&mut self, key: [u8; 32]) -> io::Result<Option<[u8; N]>> {
        self.begin()?;
        let terminal = self.walk(key, |_, _| {})?;
        let state = match terminal {
            Some((_, Node::Leaf { key: found, state })) if key == found => Some(state),
            _ => None,
        };
        self.healthy = true;
        Ok(state)
    }

    fn write(&mut self, offset: u64, node: Node<N>, end: &mut u64) -> io::Result<u64> {
        let mut bytes = [0; BRANCH_BYTES];
        let length = match node {
            Node::Leaf { key, state } => {
                bytes[0] = 1;
                bytes[1..33].copy_from_slice(&key);
                bytes[33..Self::RECORD_BYTES - CHECKSUM_BYTES].copy_from_slice(&state);
                Self::RECORD_BYTES
            }
            Node::Branch(branch) => {
                bytes[1] = branch.depth;
                bytes[2..BRANCH_HEADER_BYTES].copy_from_slice(&branch.prefix);
                bytes[BRANCH_HEADER_BYTES..BRANCH_PAYLOAD_BYTES]
                    .copy_from_slice(branch.slots.as_flattened());
                BRANCH_BYTES
            }
        };
        let next = offset
            .checked_add(length as u64)
            .filter(|next| offset == *end || *next <= *end)
            .ok_or_else(|| invalid(StateError::Offset))?;
        let payload = length - CHECKSUM_BYTES;
        let digest = checksum(offset, &bytes[..payload]);
        bytes[payload..length].copy_from_slice(&digest);
        if next > self.resident_limit as u64 {
            if let Some(resident) = self.resident.take() {
                self.write_file_at(&resident, 0)?;
            }
        }
        if let Some(resident) = &mut self.resident {
            let next = next as usize;
            if next > resident.len() {
                if next > resident.capacity() {
                    let capacity = next.max(
                        resident
                            .capacity()
                            .saturating_mul(2)
                            .min(self.resident_limit),
                    );
                    resident.reserve_exact(capacity - resident.len());
                }
                resident.resize(next, 0);
            }
            resident[offset as usize..next].copy_from_slice(&bytes[..length]);
        } else {
            self.write_file_at(&bytes[..length], offset)?;
        }
        *end = (*end).max(next);
        Ok(offset)
    }

    fn write_file_at(&mut self, bytes: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        return self.file.write_all_at(bytes, offset);
        #[cfg(not(unix))]
        {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write_all(bytes)
        }
    }

    /// Duplicates are terminal, never replacements of original authority.
    #[cfg(test)]
    pub(crate) fn insert_bytes(&mut self, key: [u8; 32], state: [u8; N]) -> io::Result<()> {
        self.put_bytes(key, state, false)
    }

    pub(crate) fn set_bytes(&mut self, key: [u8; 32], state: [u8; N]) -> io::Result<()> {
        self.put_bytes(key, state, true)
    }

    fn put_bytes(&mut self, key: [u8; 32], state: [u8; N], replace: bool) -> io::Result<()> {
        self.begin()?;
        let mut parent = None;
        let terminal = self.walk(key, |offset, branch| {
            parent = Some((offset, branch.into_owned()));
        })?;
        let mut end = self.end;
        let leaf = Node::Leaf { key, state };
        let root = match terminal {
            Some((offset, Node::Leaf { key: found, .. })) if found == key => {
                if !replace {
                    return Err(invalid(StateError::Duplicate));
                }
                self.write(offset, leaf, &mut end)?;
                self.root
            }
            terminal => {
                let new_leaf = self.write(end, leaf, &mut end)?;
                let updated = if let Some((old, node)) = terminal {
                    let depth = (0..LEVELS)
                        .find(|&d| digit(&key, d) != digit(&node.key(), d))
                        .ok_or_else(|| invalid(StateError::Path))?;
                    let mut branch = Branch {
                        depth: depth as u8,
                        prefix: prefix(key, depth),
                        slots: [EMPTY_OFFSET.to_le_bytes(); FANOUT],
                    };
                    branch.set_child(digit(&key, depth), Some(new_leaf));
                    branch.set_child(digit(&node.key(), depth), Some(old));
                    self.write(end, Node::Branch(branch), &mut end)?
                } else {
                    new_leaf
                };
                if let Some((offset, mut branch)) = parent {
                    // Child offsets are stable. No ancestor cascade is needed.
                    branch.set_child(digit(&key, usize::from(branch.depth)), Some(updated));
                    self.write(offset, Node::Branch(branch), &mut end)?;
                    self.root
                } else {
                    Some(updated)
                }
            }
        };
        // Failure may have changed existing bytes. Terminal health forbids
        // reuse; retaining these bounds is not rollback or a usable old image.
        self.root = root;
        self.end = end;
        self.healthy = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

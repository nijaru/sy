//! Bounded, readless validation of selected names before one main capture.
//! Finishing consumes the probe; neither placement returns a SOURCE lease.
#[cfg(all(test, unix))]
mod tests;
use super::source::Source;
use crate::engine::domain::Entry;
use crate::protocol::{
    FrameKind, WireEntryKind, WireFileBasis, WireFileBegin, WireGroupMember, WireGroupOpen,
    WireGroupRole,
};
use crate::remote::group::{source_client::CandidateDeclarations, GroupError};
use crate::remote::source_file::SourceObservation;

type Result<T> = std::result::Result<T, GroupError>;

pub(crate) enum CandidateProbe {
    Native(Box<SourceObservation>),
    Connected {
        lease: Box<CandidateDeclarations>,
        count: u64,
    },
}

impl Source<'_> {
    pub(crate) async fn candidate_probe(&self, first: &Entry) -> Result<CandidateProbe> {
        let identity = first
            .identity
            .ok_or(GroupError::Phase("missing source candidate identity"))?;
        if !first.is_file() {
            return Err(GroupError::Phase("source candidate must be a file"));
        }
        match self {
            Self::Native(root) => {
                let rooted = root.rooted();
                let first = first.clone();
                let observation = tokio::task::spawn_blocking(move || {
                    SourceObservation::capture_blocking(rooted, first.path, identity, first.size)
                })
                .await
                .map_err(|error| GroupError::Worker(error.to_string()))??;
                Ok(CandidateProbe::Native(Box::new(observation)))
            }
            Self::Connected(endpoint) => {
                endpoint.remote.require_pull(FrameKind::GroupOpen)?;
                let lease = CandidateDeclarations::open(
                    endpoint.remote.sender(),
                    WireGroupOpen {
                        role: WireGroupRole::SourceCandidates,
                        xattrs: false,
                        acls: false,
                        source_flags: false,
                        file: WireFileBegin::delta(
                            crate::remote::path::encode_relative_path(first.path.as_path())?,
                            first.size,
                            WireFileBasis::new(first.size, *identity.as_bytes()),
                        ),
                    },
                )
                .await?;
                Ok(CandidateProbe::Connected {
                    lease: Box::new(lease),
                    count: 0,
                })
            }
        }
    }
}

impl CandidateProbe {
    pub(crate) async fn declare(self, candidate: &Entry) -> Result<Self> {
        let identity = candidate
            .identity
            .ok_or(GroupError::Phase("missing source candidate identity"))?;
        if !candidate.is_file() {
            return Err(GroupError::Phase("source candidate must be a file"));
        }
        match self {
            Self::Native(observation) => {
                let path = candidate.path.clone();
                let observation = tokio::task::spawn_blocking(move || {
                    observation.validate_member_blocking(&path, identity)?;
                    Ok::<_, GroupError>(observation)
                })
                .await
                .map_err(|error| GroupError::Worker(error.to_string()))??;
                Ok(Self::Native(observation))
            }
            Self::Connected { mut lease, count } => {
                lease
                    .declare(WireGroupMember {
                        ordinal: count,
                        path: crate::remote::path::encode_relative_path(candidate.path.as_path())?,
                        observation: Some((WireEntryKind::File, *identity.as_bytes())),
                    })
                    .await?;
                Ok(Self::Connected {
                    lease,
                    count: count
                        .checked_add(1)
                        .ok_or(GroupError::Phase("source candidate count overflow"))?,
                })
            }
        }
    }

    pub(crate) async fn finish(self) -> Result<()> {
        match self {
            Self::Native(observation) => {
                tokio::task::spawn_blocking(move || drop(observation))
                    .await
                    .map_err(|error| GroupError::Worker(error.to_string()))?;
                Ok(())
            }
            Self::Connected { lease, .. } => (*lease).probe().await,
        }
    }
}

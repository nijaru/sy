//! Positive classification for retrying a joined SOURCE race. Unknown worker,
//! cleanup, publication and transport failures never become retry permission.
use crate::error::SyncError;
use crate::remote::runtime::RemoteSessionError;
use crate::remote::transfer::RemoteTransferError;
use crate::rooted_fs::RootedFsError;

pub(crate) fn rooted(error: &RootedFsError) -> bool {
    matches!(
        error,
        RootedFsError::SourceBindingChanged(_) | RootedFsError::SourceRaceCutoff
    )
}

pub(crate) fn local(error: &SyncError) -> bool {
    match error {
        SyncError::SourceChanged { .. } => true,
        SyncError::Io(error) => error
            .get_ref()
            .and_then(|error| error.downcast_ref::<RootedFsError>())
            .is_some_and(rooted),
        _ => false,
    }
}

pub(crate) fn transfer(error: &RemoteTransferError) -> bool {
    match error {
        RemoteTransferError::SourceChanged { .. } => true,
        RemoteTransferError::RootedFs(error) => rooted(error),
        RemoteTransferError::Local(error) => local(error),
        _ => false,
    }
}

pub(crate) fn session(error: &RemoteSessionError) -> bool {
    match error {
        RemoteSessionError::Transfer(error) => transfer(error),
        _ => false,
    }
}

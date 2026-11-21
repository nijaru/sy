//! Explicit fixture integrity checks. Destination admission must never replay
//! these unrelated bindings; real readers validate only the binding they use.
use super::*;

impl SourceInventory {
    pub(in crate::rooted_fs) fn check_all_fixture_bindings(&self) -> Result<()> {
        self.with_original_batch(|catalogue, _| {
            for ordinal in 0..self.count {
                let (key, original, _) = catalogue.original_at(ordinal)?;
                let path = catalogue.original_path(key, &original)?;
                let result = catalogue.validate_native_binding(&self.rooted, &path, true);
                catalogue.native_result(result)?;
                self.rooted
                    .pause_mutation(PublicationPausePoint::AfterSourceValidation);
            }
            Ok(())
        })
    }
}

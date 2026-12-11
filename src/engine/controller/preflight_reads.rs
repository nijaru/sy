//! Read ahead only across entries that cannot start a directory replacement or
//! change spelling. The controller still consumes every decision in merge order.
use super::*;
use crate::engine::planner::ComparisonMode;
use crate::engine::reconcile::SpellingScope;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Observations {
    pub selected: Option<bool>,
    pub in_scope: Option<bool>,
    pub equal: Option<bool>,
}

pub(super) struct ReadWindow {
    pub ready: VecDeque<(ReconcileItem, Observations)>,
    policy: ComparisonPolicy,
    mirror: bool,
}

impl ReadWindow {
    pub fn new(policy: ComparisonPolicy, mirror: bool) -> Self {
        Self {
            ready: VecDeque::new(),
            policy,
            mirror,
        }
    }

    pub async fn fill<Fut, DFut>(
        &mut self,
        reconciler: &mut OrderedReconciler,
        spelling: Option<SpellingScope<'_>>,
        stop: &PreflightStop,
        selection: &mut impl FnMut(&Entry) -> bool,
        delete: &mut impl FnMut(&Entry) -> DFut,
        compare: &mut impl FnMut(Entry, Entry) -> Fut,
    ) -> Result<()>
    where
        Fut: Future<Output = Result<bool>>,
        DFut: Future<Output = Result<bool>>,
    {
        let mut scopes = Vec::new();
        let mut hashes = Vec::new();
        while self.ready.len() < reconciler.preflight_window.get() {
            stop.check()?;
            let Some(item) = reconciler.next_planned(spelling, stop, selection).await? else {
                break;
            };
            let mut observed = Observations::default();
            let destination = match &item {
                ReconcileItem::DestinationOnly(entry) if self.mirror && !entry.is_protected() => {
                    entry
                }
                ReconcileItem::Matched {
                    source,
                    destination,
                    respell: false,
                } if source.is_file()
                    && destination.is_file()
                    && !source.is_protected()
                    && !destination.is_protected() =>
                {
                    // Resolve selection before looking ahead: the next merge step
                    // may switch to replay of a case-folded suffix.
                    let selected = reconciler.source_in_scope(source, selection).await?;
                    observed.selected = Some(selected);
                    if selected && self.policy.mode == ComparisonMode::Checksum {
                        // Use the planner's skip/update rules, not a prediction
                        // based on size. Mount time precision affects metadata
                        // after comparison, never the need for a checksum.
                        if let PlanDecision::NeedContentComparison {
                            source,
                            destination,
                        } = plan_entry(
                            source.clone(),
                            Some(destination.clone()),
                            destination.path.clone(),
                            self.policy,
                        ) {
                            hashes.push((self.ready.len(), source, destination));
                        }
                    }
                    destination
                }
                _ => {
                    self.ready.push_back((item, observed));
                    break;
                }
            };
            if self.mirror {
                scopes.push(delete(destination));
            }
            self.ready.push_back((item, observed));
        }
        // No request is polled until the batch is formed. Drain each wave even
        // on error, and never admit hashes after a failed protection check.
        stop.check()?;
        let results = futures::future::join_all(scopes).await;
        for ((_, observed), result) in self.ready.iter_mut().zip(results) {
            observed.in_scope = Some(result?);
        }
        stop.check()?;
        let comparisons = hashes.into_iter().map(|(index, source, destination)| {
            let query = compare(source, destination);
            async move { (index, query.await) }
        });
        for (index, result) in futures::future::join_all(comparisons).await {
            self.ready[index].1.equal = Some(result?);
        }
        stop.check()
    }
}

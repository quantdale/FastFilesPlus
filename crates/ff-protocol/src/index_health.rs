//! Pure index health derivation and detail condition reporting.

/// Headline volume index health status, ordered by precedence:
/// `Unavailable > CurrentlyIndexing > NeedsReconciliation > PartiallyIndexed > FullyIndexed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexHealth {
    FullyIndexed,
    CurrentlyIndexing,
    PartiallyIndexed,
    Unavailable,
    NeedsReconciliation,
}

/// Discrete underlying conditions observed for a single volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VolumeIndexConditions {
    pub privileged_connection_active: bool,
    pub reachable: bool,
    pub scanning: bool,
    pub needs_reconciliation: bool,
    pub partially_indexed: bool,
}

/// Individual conditions surfaced in the per-volume detail view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexCondition {
    Unavailable,
    CurrentlyIndexing,
    NeedsReconciliation,
    PartiallyIndexed,
    FullyIndexed,
}

#[must_use]
pub const fn derive_index_health(conditions: &VolumeIndexConditions) -> IndexHealth {
    if !conditions.privileged_connection_active || !conditions.reachable {
        return IndexHealth::Unavailable;
    }
    if conditions.scanning {
        return IndexHealth::CurrentlyIndexing;
    }
    if conditions.needs_reconciliation {
        return IndexHealth::NeedsReconciliation;
    }
    if conditions.partially_indexed {
        return IndexHealth::PartiallyIndexed;
    }
    IndexHealth::FullyIndexed
}

#[must_use]
pub const fn index_health_name(health: IndexHealth) -> &'static str {
    match health {
        IndexHealth::FullyIndexed => "Fully Indexed",
        IndexHealth::CurrentlyIndexing => "Currently Indexing",
        IndexHealth::PartiallyIndexed => "Partially Indexed",
        IndexHealth::Unavailable => "Unavailable",
        IndexHealth::NeedsReconciliation => "Needs Reconciliation",
    }
}

/// Returns every applicable condition in precedence order; always non-empty.
#[must_use]
pub fn applicable_index_conditions(conditions: &VolumeIndexConditions) -> Vec<IndexCondition> {
    let mut result = Vec::new();
    if !conditions.privileged_connection_active || !conditions.reachable {
        result.push(IndexCondition::Unavailable);
    }
    if conditions.scanning {
        result.push(IndexCondition::CurrentlyIndexing);
    }
    if conditions.needs_reconciliation {
        result.push(IndexCondition::NeedsReconciliation);
    }
    if conditions.partially_indexed {
        result.push(IndexCondition::PartiallyIndexed);
    }
    if result.is_empty() {
        result.push(IndexCondition::FullyIndexed);
    }
    result
}

#[must_use]
pub const fn index_condition_name(condition: IndexCondition) -> &'static str {
    match condition {
        IndexCondition::Unavailable => "Unavailable",
        IndexCondition::CurrentlyIndexing => "Currently Indexing",
        IndexCondition::NeedsReconciliation => "Needs Reconciliation",
        IndexCondition::PartiallyIndexed => "Partially Indexed",
        IndexCondition::FullyIndexed => "Fully Indexed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_and_detail_preservation() {
        let healthy = VolumeIndexConditions {
            privileged_connection_active: true,
            reachable: true,
            ..Default::default()
        };
        assert_eq!(derive_index_health(&healthy), IndexHealth::FullyIndexed);
        assert_eq!(
            applicable_index_conditions(&healthy),
            vec![IndexCondition::FullyIndexed]
        );

        let disconnected_mid_scan = VolumeIndexConditions {
            privileged_connection_active: false,
            reachable: true,
            scanning: true,
            needs_reconciliation: true,
            partially_indexed: true,
        };
        assert_eq!(
            derive_index_health(&disconnected_mid_scan),
            IndexHealth::Unavailable
        );
        assert_eq!(
            applicable_index_conditions(&disconnected_mid_scan),
            vec![
                IndexCondition::Unavailable,
                IndexCondition::CurrentlyIndexing,
                IndexCondition::NeedsReconciliation,
                IndexCondition::PartiallyIndexed,
            ]
        );

        assert_eq!(
            derive_index_health(&VolumeIndexConditions {
                privileged_connection_active: true,
                reachable: true,
                scanning: true,
                needs_reconciliation: true,
                partially_indexed: true,
            }),
            IndexHealth::CurrentlyIndexing
        );
        assert_eq!(
            derive_index_health(&VolumeIndexConditions {
                privileged_connection_active: true,
                reachable: true,
                scanning: false,
                needs_reconciliation: true,
                partially_indexed: true,
            }),
            IndexHealth::NeedsReconciliation
        );
        assert_eq!(
            derive_index_health(&VolumeIndexConditions {
                privileged_connection_active: true,
                reachable: true,
                scanning: false,
                needs_reconciliation: false,
                partially_indexed: true,
            }),
            IndexHealth::PartiallyIndexed
        );
    }
}

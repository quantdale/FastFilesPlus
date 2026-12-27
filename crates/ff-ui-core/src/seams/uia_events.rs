//! UIA event notifications and lock-free event router (`UiaEvents.h`).

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiaEventKind {
    #[default]
    FocusChanged,
    SelectionInvalidated,
    ElementAddedToSelection,
    ElementRemovedFromSelection,
    StructureChanged,
    StructureBulkRemoved,
    StructureBulkAdded,
    Invoked,
    PropertyChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaEventNotification {
    pub kind: UiaEventKind,
    pub pane: i32,
    pub column: i32,
    pub row: i32,
    pub home_section: i32,
    pub home_index: i32,
    pub home: bool,
    pub group: bool,
    pub search: bool,
    pub search_index: usize,
    pub treemap: bool,
    pub treemap_scope_hash: u64,
    pub treemap_tile_hash: u64,
    pub property_id: i32,
    pub property_old_value: bool,
    pub property_new_value: bool,
    pub property_old_text: String,
    pub property_new_text: String,
}

impl Default for UiaEventNotification {
    fn default() -> Self {
        Self {
            kind: UiaEventKind::FocusChanged,
            pane: -1,
            column: -1,
            row: -1,
            home_section: -1,
            home_index: -1,
            home: false,
            group: false,
            search: false,
            search_index: 0,
            treemap: false,
            treemap_scope_hash: 0,
            treemap_tile_hash: 0,
            property_id: 0,
            property_old_value: false,
            property_new_value: false,
            property_old_text: String::new(),
            property_new_text: String::new(),
        }
    }
}

pub type UiaEventCallback = Arc<dyn Fn(&UiaEventNotification) + Send + Sync>;

#[derive(Clone, Default)]
pub struct UiaEventRouter {
    sink: Option<UiaEventCallback>,
}

impl UiaEventRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set<F>(&mut self, sink: F)
    where
        F: Fn(&UiaEventNotification) + Send + Sync + 'static,
    {
        self.sink = Some(Arc::new(sink));
    }

    pub fn set_arc(&mut self, sink: UiaEventCallback) {
        self.sink = Some(sink);
    }

    #[must_use]
    pub fn has_sink(&self) -> bool {
        self.sink.is_some()
    }

    pub fn notify(&self, notification: &UiaEventNotification) {
        if let Some(sink) = &self.sink {
            sink(notification);
        }
    }

    pub fn clear(&mut self) {
        self.sink = None;
    }
}

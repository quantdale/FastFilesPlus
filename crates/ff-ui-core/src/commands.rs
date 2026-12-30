//! Command registry, baseline 55-command catalog, fuzzy command palette search,
//! and JSON v1 shortcut persistence (`CommandSystem.h/.cpp`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

pub mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const F1: u16 = 0x70;
    pub const F2: u16 = 0x71;
    pub const F4: u16 = 0x73;
    pub const F5: u16 = 0x74;
    pub const F9: u16 = 0x78;
    pub const F24: u16 = 0x87;
    pub const OEM_COMMA: u16 = 0xBC;
    pub const OEM_5: u16 = 0xDC;
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SelectionKind {
    #[default]
    Empty = 1 << 0,
    SingleFile = 1 << 1,
    SingleFolder = 1 << 2,
    MultipleFiles = 1 << 3,
    MultipleFolders = 1 << 4,
    Mixed = 1 << 5,
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct SelectionApplicability: u32 {
        const EMPTY            = 1 << 0;
        const SINGLE_FILE      = 1 << 1;
        const SINGLE_FOLDER    = 1 << 2;
        const MULTIPLE_FILES   = 1 << 3;
        const MULTIPLE_FOLDERS = 1 << 4;
        const MIXED            = 1 << 5;
    }
}

impl SelectionApplicability {
    pub const ANY_SELECTION: Self = Self::from_bits_truncate(
        Self::EMPTY.bits()
            | Self::SINGLE_FILE.bits()
            | Self::SINGLE_FOLDER.bits()
            | Self::MULTIPLE_FILES.bits()
            | Self::MULTIPLE_FOLDERS.bits()
            | Self::MIXED.bits(),
    );

    pub const ANY_ITEM: Self = Self::from_bits_truncate(
        Self::SINGLE_FILE.bits()
            | Self::SINGLE_FOLDER.bits()
            | Self::MULTIPLE_FILES.bits()
            | Self::MULTIPLE_FOLDERS.bits()
            | Self::MIXED.bits(),
    );

    pub const SINGLE_ITEM: Self =
        Self::from_bits_truncate(Self::SINGLE_FILE.bits() | Self::SINGLE_FOLDER.bits());

    pub const MULTIPLE_ITEMS: Self = Self::from_bits_truncate(
        Self::MULTIPLE_FILES.bits() | Self::MULTIPLE_FOLDERS.bits() | Self::MIXED.bits(),
    );

    #[must_use]
    pub const fn from_kind(kind: SelectionKind) -> Self {
        Self::from_bits_truncate(kind as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ShortcutScope {
    Global,
    #[default]
    ActiveView,
}

#[must_use]
pub const fn is_shortcut_dispatch_allowed(scope: ShortcutScope, native_edit_focused: bool) -> bool {
    !native_edit_focused || matches!(scope, ShortcutScope::Global)
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
    pub struct KeyModifiers: u8 {
        const NONE    = 0;
        const CONTROL = 1 << 0;
        const SHIFT   = 1 << 1;
        const ALT     = 1 << 2;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct KeyChord {
    pub virtual_key: u16,
    pub modifiers: KeyModifiers,
}

impl KeyChord {
    #[must_use]
    pub const fn new(virtual_key: u16, modifiers: KeyModifiers) -> Self {
        Self {
            virtual_key,
            modifiers,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub command_id: String,
    pub chord: KeyChord,
    pub scope: ShortcutScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionItem {
    pub path: String,
    pub is_directory: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandContext {
    pub selection_kind: SelectionKind,
    pub clipboard_compatible: bool,
    pub browse_workspace: bool,
    pub file_operations_outstanding: bool,
}

impl Default for CommandContext {
    fn default() -> Self {
        Self {
            selection_kind: SelectionKind::Empty,
            clipboard_compatible: false,
            browse_workspace: true,
            file_operations_outstanding: false,
        }
    }
}

pub type CommandHandler = Arc<dyn Fn(&[String]) + Send + Sync>;
pub type EnabledPredicate = Arc<dyn Fn(&CommandContext) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct CommandDescriptor {
    pub command_id: String,
    pub display_name: String,
    pub category: String,
    pub default_shortcut: Option<KeyChord>,
    pub applicability: SelectionApplicability,
    pub scope: ShortcutScope,
    pub enabled_predicate: Option<EnabledPredicate>,
    pub handler: CommandHandler,
    pub disabled_reason: String,
    pub palette_hidden: bool,
}

impl std::fmt::Debug for CommandDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandDescriptor")
            .field("command_id", &self.command_id)
            .field("display_name", &self.display_name)
            .field("category", &self.category)
            .field("default_shortcut", &self.default_shortcut)
            .field("applicability", &self.applicability)
            .field("scope", &self.scope)
            .field("disabled_reason", &self.disabled_reason)
            .field("palette_hidden", &self.palette_hidden)
            .finish_non_exhaustive()
    }
}

#[must_use]
pub fn command_enabled(command: &CommandDescriptor, context: &CommandContext) -> bool {
    if !command
        .applicability
        .intersects(SelectionApplicability::from_kind(context.selection_kind))
    {
        return false;
    }
    if let Some(pred) = &command.enabled_predicate
        && !pred(context)
    {
        return false;
    }
    if !context.browse_workspace {
        let id = command.command_id.as_str();
        if matches!(
            id,
            "file.paste"
                | "file.new-folder"
                | "file.new-file"
                | "selection.select-all"
                | "navigation.up"
                | "navigation.refresh"
                | "item.copy-relative-path"
        ) || (id == "item.open-terminal" && context.selection_kind == SelectionKind::Empty)
        {
            return false;
        }
    }
    true
}

#[must_use]
pub fn command_uses_selection(command: &CommandDescriptor) -> bool {
    !command
        .applicability
        .contains(SelectionApplicability::EMPTY)
        || command.command_id.starts_with("item.")
}

#[derive(Default)]
pub struct CommandRegistry {
    commands: Vec<CommandDescriptor>,
    index_by_id: HashMap<String, usize>,
}

impl CommandRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, descriptor: CommandDescriptor) -> bool {
        if descriptor.command_id.is_empty() || self.index_by_id.contains_key(&descriptor.command_id)
        {
            return false;
        }
        let idx = self.commands.len();
        self.index_by_id.insert(descriptor.command_id.clone(), idx);
        self.commands.push(descriptor);
        true
    }

    pub fn register_range(&mut self, descriptors: Vec<CommandDescriptor>) -> bool {
        let mut ok = true;
        for d in descriptors {
            ok = self.register(d) && ok;
        }
        ok
    }

    #[must_use]
    pub fn find(&self, command_id: &str) -> Option<&CommandDescriptor> {
        self.index_by_id
            .get(command_id)
            .and_then(|&idx| self.commands.get(idx))
    }

    #[must_use]
    pub fn query(&self, context: &CommandContext) -> Vec<&CommandDescriptor> {
        let kind = SelectionApplicability::from_kind(context.selection_kind);
        self.commands
            .iter()
            .filter(|cmd| cmd.applicability.intersects(kind))
            .collect()
    }

    #[must_use]
    pub fn commands(&self) -> &[CommandDescriptor] {
        &self.commands
    }

    pub fn invoke(&self, command_id: &str, context: &CommandContext, selection: &[String]) -> bool {
        let Some(descriptor) = self.find(command_id) else {
            return false;
        };
        if !command_enabled(descriptor, context) {
            return false;
        }
        (descriptor.handler)(selection);
        true
    }
}

#[must_use]
pub fn classify_selection(selection: &[SelectionItem]) -> SelectionKind {
    if selection.is_empty() {
        return SelectionKind::Empty;
    }
    if selection.len() == 1 {
        return if selection[0].is_directory {
            SelectionKind::SingleFolder
        } else {
            SelectionKind::SingleFile
        };
    }
    let first_dir = selection[0].is_directory;
    if selection.iter().all(|item| item.is_directory == first_dir) {
        if first_dir {
            SelectionKind::MultipleFolders
        } else {
            SelectionKind::MultipleFiles
        }
    } else {
        SelectionKind::Mixed
    }
}

#[must_use]
pub fn selection_paths(selection: &[SelectionItem]) -> Vec<String> {
    selection.iter().map(|i| i.path.clone()).collect()
}

pub type HandlerResolver = Arc<dyn Fn(&str) -> CommandHandler + Send + Sync>;

#[must_use]
pub fn noop_handler() -> CommandHandler {
    Arc::new(|_| {})
}

#[allow(clippy::too_many_arguments)]
fn register_one(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
    id: &str,
    name: &str,
    category: &str,
    applicability: SelectionApplicability,
    scope: ShortcutScope,
    shortcut: Option<KeyChord>,
    predicate: Option<EnabledPredicate>,
    disabled_reason: &str,
    palette_hidden: bool,
) -> bool {
    registry.register(CommandDescriptor {
        command_id: id.to_owned(),
        display_name: name.to_owned(),
        category: category.to_owned(),
        default_shortcut: shortcut,
        applicability,
        scope,
        enabled_predicate: predicate,
        handler: resolve(id),
        disabled_reason: disabled_reason.to_owned(),
        palette_hidden,
    })
}

pub fn register_file_operation_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    let mut ok = true;
    ok = register_one(
        registry,
        resolve,
        "file.new-folder",
        "New Folder",
        "File",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(
            b'N' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "Requires a browsable folder",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.new-file",
        "New File",
        "File",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a browsable folder",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.copy",
        "Copy",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(b'C' as u16, KeyModifiers::CONTROL)),
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.duplicate",
        "Duplicate",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.cut",
        "Cut",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(b'X' as u16, KeyModifiers::CONTROL)),
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.paste",
        "Paste",
        "File",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(b'V' as u16, KeyModifiers::CONTROL)),
        Some(Arc::new(|c| c.clipboard_compatible)),
        "No compatible files on the Clipboard",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.rename",
        "Rename",
        "File",
        SelectionApplicability::SINGLE_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::F2, KeyModifiers::NONE)),
        None,
        "Requires a single selected item",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.batch-rename",
        "Batch Rename",
        "File",
        SelectionApplicability::MULTIPLE_ITEMS,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(
            b'R' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "Requires multiple selected items",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.compress-zip",
        "Compress to ZIP",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.extract-here",
        "Extract Archive Here",
        "File",
        SelectionApplicability::SINGLE_FILE,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a single selected archive file",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.delete",
        "Delete",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::DELETE, KeyModifiers::NONE)),
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.delete-permanently",
        "Delete Permanently",
        "File",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::DELETE, KeyModifiers::SHIFT)),
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.cancel-operations",
        "Cancel File Operations",
        "File",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        None,
        Some(Arc::new(|c| c.file_operations_outstanding)),
        "No file operations are running or queued",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "file.undo",
        "Undo Last File Operation",
        "File",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(b'Z' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok
}

pub fn register_navigation_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    let mut ok = true;
    ok = register_one(
        registry,
        resolve,
        "navigation.back",
        "Back",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::LEFT, KeyModifiers::ALT)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.forward",
        "Forward",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::RIGHT, KeyModifiers::ALT)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.home",
        "Home",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(vk::HOME, KeyModifiers::ALT)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.up",
        "Up",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::BACK, KeyModifiers::NONE)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.refresh",
        "Refresh",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::F5, KeyModifiers::NONE)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.focus-path",
        "Focus Path Entry",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'L' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.new-tab",
        "New Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'T' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.close-tab",
        "Close Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'W' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.next-tab",
        "Next Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(vk::TAB, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.previous-tab",
        "Previous Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            vk::TAB,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.reopen-tab",
        "Reopen Closed Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'T' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.add-bookmark",
        "Pin Current Folder",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'D' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.duplicate-tab",
        "Duplicate Tab",
        "Navigation",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        None,
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.toggle-sidebar",
        "Toggle Sidebar",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'B' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.toggle-column-view",
        "Toggle Dual Pane",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        None,
        None,
        "",
        true,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "navigation.toggle-dual-pane",
        "Toggle Dual Pane",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(vk::OEM_5, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.toggle-details-pane",
        "Toggle Details Pane",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'P' as u16, KeyModifiers::ALT)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.mode.columns",
        "List View",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'1' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.mode.details",
        "Details View",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'2' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.mode.grid",
        "Grid View",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'3' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.sort-menu",
        "Sort By\u{2026}",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        None,
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.toggle-hidden",
        "Show/Hide Hidden Files",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'H' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.quick-filter",
        "Filter Current Folder",
        "View",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(
            b'F' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "view.quick-look",
        "Quick Look Preview",
        "View",
        SelectionApplicability::SINGLE_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::SPACE, KeyModifiers::NONE)),
        None,
        "Requires a single selected item",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "selection.select-all",
        "Select All",
        "Selection",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(b'A' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok
}

pub fn register_search_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    register_one(
        registry,
        resolve,
        "search.focus",
        "Search",
        "Search",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(b'F' as u16, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    )
}

pub fn register_storage_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    register_one(
        registry,
        resolve,
        "storage.analyze",
        "Analyze Storage",
        "Storage",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'S' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    )
}

pub fn register_properties_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    register_one(
        registry,
        resolve,
        "item.properties",
        "Properties",
        "Item",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(vk::RETURN, KeyModifiers::ALT)),
        None,
        "Requires a selection",
        false,
    )
}

pub fn register_shell_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    let mut ok = true;
    ok = register_one(
        registry,
        resolve,
        "item.open",
        "Open",
        "Item",
        SelectionApplicability::SINGLE_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a single selected item",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.open-with",
        "Open With",
        "Item",
        SelectionApplicability::SINGLE_FILE,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a single selected file",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.copy-path",
        "Copy Path",
        "Item",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        Some(KeyChord::new(
            b'C' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.copy-relative-path",
        "Copy Relative Path",
        "Item",
        SelectionApplicability::ANY_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a selection",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.open-containing-folder",
        "Open Containing Folder",
        "Item",
        SelectionApplicability::SINGLE_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a single selected item",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.reveal-in-explorer",
        "Reveal in File Explorer",
        "Item",
        SelectionApplicability::SINGLE_ITEM,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a single selected item",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "item.open-terminal",
        "Open Terminal Here",
        "Item",
        SelectionApplicability::EMPTY | SelectionApplicability::SINGLE_FOLDER,
        ShortcutScope::ActiveView,
        None,
        None,
        "Requires a folder or an empty location",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "app.toggle-theme",
        "Toggle Dark / Light Theme",
        "Application",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(vk::F9, KeyModifiers::NONE)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "app.settings",
        "Settings",
        "Application",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(vk::OEM_COMMA, KeyModifiers::CONTROL)),
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "app.open-logs",
        "Open Logs Folder",
        "Application",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        None,
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "app.last-operation-errors",
        "Last Operation Errors",
        "Application",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        None,
        None,
        "",
        false,
    ) && ok;
    ok = register_one(
        registry,
        resolve,
        "app.command-palette",
        "Open Command Palette",
        "Application",
        SelectionApplicability::ANY_SELECTION,
        ShortcutScope::Global,
        Some(KeyChord::new(
            b'P' as u16,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        None,
        "",
        false,
    ) && ok;
    ok
}

pub fn register_baseline_commands(
    registry: &mut CommandRegistry,
    resolve: &dyn Fn(&str) -> CommandHandler,
) -> bool {
    register_file_operation_commands(registry, resolve)
        && register_navigation_commands(registry, resolve)
        && register_search_commands(registry, resolve)
        && register_storage_commands(registry, resolve)
        && register_properties_commands(registry, resolve)
        && register_shell_commands(registry, resolve)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindResult {
    Applied,
    Conflict,
    UnknownCommand,
    InvalidBinding,
}

fn is_valid_chord(chord: KeyChord) -> bool {
    let valid_mask = KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT;
    chord.virtual_key != 0 && (chord.modifiers.bits() & !valid_mask.bits()) == 0
}

fn parse_modifiers(value: &str) -> Result<KeyModifiers, ()> {
    let mut result = KeyModifiers::NONE;
    for ch in value.chars() {
        match ch {
            'C' => result |= KeyModifiers::CONTROL,
            'S' => result |= KeyModifiers::SHIFT,
            'A' => result |= KeyModifiers::ALT,
            _ => return Err(()),
        }
    }
    Ok(result)
}

fn format_modifiers(modifiers: KeyModifiers) -> String {
    let mut result = String::new();
    if modifiers.contains(KeyModifiers::CONTROL) {
        result.push('C');
    }
    if modifiers.contains(KeyModifiers::SHIFT) {
        result.push('S');
    }
    if modifiers.contains(KeyModifiers::ALT) {
        result.push('A');
    }
    result
}

#[derive(Debug, Deserialize, Serialize)]
struct ShortcutDocumentJson {
    #[serde(default = "default_version")]
    version: u32,
    bindings: Vec<ShortcutEntryJson>,
}

const fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShortcutEntryJson {
    command_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modifiers: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unbound: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct ShortcutMap {
    defaults: BTreeMap<String, ShortcutBinding>,
    customizations: BTreeMap<String, Option<ShortcutBinding>>,
    command_scopes: BTreeMap<String, ShortcutScope>,
}

/// Extra keys for commands whose shortcut is set elsewhere, or that have none to set.
const ALIASES: [(KeyChord, &str); 7] = [
    (
        KeyChord::new(b'K' as u16, KeyModifiers::CONTROL),
        "app.command-palette",
    ),
    (
        KeyChord::new(b'E' as u16, KeyModifiers::CONTROL),
        "search.focus",
    ),
    (
        KeyChord::new(b'D' as u16, KeyModifiers::ALT),
        "navigation.focus-path",
    ),
    (
        KeyChord::new(vk::F4, KeyModifiers::NONE),
        "navigation.focus-path",
    ),
    (KeyChord::new(vk::UP, KeyModifiers::ALT), "navigation.up"),
    (
        KeyChord::new(b'N' as u16, KeyModifiers::CONTROL),
        "file.new_window",
    ),
    (
        KeyChord::new(b'Y' as u16, KeyModifiers::CONTROL),
        K_REDO_COMMAND,
    ),
];
const K_REDO_COMMAND: &str = "edit.redo";

/// Shortcuts of the active view that mean nothing to a text box, so they work from one too.
const USABLE_IN_TEXT_BOX: [(KeyChord, &str); 4] = [
    (
        KeyChord::new(vk::F5, KeyModifiers::NONE),
        "navigation.refresh",
    ),
    (
        KeyChord::new(vk::LEFT, KeyModifiers::ALT),
        "navigation.back",
    ),
    (
        KeyChord::new(vk::RIGHT, KeyModifiers::ALT),
        "navigation.forward",
    ),
    (
        KeyChord::new(
            b'N' as u16,
            KeyModifiers::CONTROL.union(KeyModifiers::SHIFT),
        ),
        "file.new-folder",
    ),
];

impl ShortcutMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_defaults(&mut self, registry: &CommandRegistry) {
        self.defaults.clear();
        self.customizations.clear();
        self.command_scopes.clear();
        for cmd in registry.commands() {
            self.command_scopes
                .insert(cmd.command_id.clone(), cmd.scope);
            if let Some(chord) = cmd.default_shortcut {
                self.defaults.insert(
                    cmd.command_id.clone(),
                    ShortcutBinding {
                        command_id: cmd.command_id.clone(),
                        chord,
                        scope: cmd.scope,
                    },
                );
            }
        }
    }

    #[must_use]
    pub fn find_by_command(&self, command_id: &str) -> Option<&ShortcutBinding> {
        if let Some(custom) = self.customizations.get(command_id) {
            return custom.as_ref();
        }
        self.defaults.get(command_id)
    }

    #[must_use]
    pub fn find_by_chord(&self, chord: KeyChord, scope: ShortcutScope) -> Option<&ShortcutBinding> {
        let effective = self.effective_bindings();
        for binding in &effective {
            if binding.chord == chord && binding.scope == scope {
                return self.find_by_command(&binding.command_id);
            }
        }
        if scope == ShortcutScope::Global
            && chord.virtual_key == b'P' as u16
            && chord.modifiers == KeyModifiers::CONTROL
        {
            let claimed = effective.iter().any(|b| b.chord == chord);
            if !claimed {
                return self.find_by_command("app.command-palette");
            }
        }
        None
    }

    /// The command that a pressed chord runs, or `None` if the key press is not a shortcut.
    ///
    /// `types_text` tells that the keyboard layout turns the key press into a character, which
    /// Windows reports as Ctrl+Alt for AltGr.
    #[must_use]
    pub fn command_for_key(
        &self,
        chord: KeyChord,
        native_edit_focused: bool,
        types_text: bool,
    ) -> Option<&str> {
        if types_text || Self::is_windows_reserved(chord) {
            return None;
        }
        if let Some(binding) = self.find_by_chord(chord, ShortcutScope::Global) {
            return Some(&binding.command_id);
        }
        if let Some(binding) = self.find_by_chord(chord, ShortcutScope::ActiveView) {
            let id = binding.command_id.as_str();
            return (is_shortcut_dispatch_allowed(ShortcutScope::ActiveView, native_edit_focused)
                || USABLE_IN_TEXT_BOX.contains(&(chord, id)))
            .then_some(id);
        }
        let (_, id) = ALIASES.into_iter().find(|(alias, _)| *alias == chord)?;
        let removed = matches!(self.customizations.get(id), Some(None));
        // A text box has its own redo.
        let taken = native_edit_focused && id == K_REDO_COMMAND;
        (!removed && !taken).then_some(id)
    }

    #[must_use]
    pub fn effective_bindings(&self) -> Vec<ShortcutBinding> {
        let mut result = Vec::new();
        for (id, binding) in &self.defaults {
            match self.customizations.get(id) {
                None => result.push(binding.clone()),
                Some(Some(custom)) => result.push(custom.clone()),
                Some(None) => {}
            }
        }
        for (id, custom) in &self.customizations {
            if let Some(b) = custom
                && !self.defaults.contains_key(id)
            {
                result.push(b.clone());
            }
        }
        result
    }

    pub fn rebind(
        &mut self,
        command_id: &str,
        chord: KeyChord,
        reassign_conflict: bool,
    ) -> RebindResult {
        if !is_valid_chord(chord) {
            return RebindResult::InvalidBinding;
        }
        let existing_scope = self
            .find_by_command(command_id)
            .map(|b| b.scope)
            .or_else(|| self.command_scopes.get(command_id).copied());
        let Some(scope) = existing_scope else {
            return RebindResult::UnknownCommand;
        };

        let mut conflicts = Vec::new();
        for binding in self.effective_bindings() {
            if binding.command_id != command_id && binding.chord == chord {
                if !reassign_conflict {
                    return RebindResult::Conflict;
                }
                conflicts.push(binding.command_id);
            }
        }
        for conflict_id in conflicts {
            self.customizations.insert(conflict_id, None);
        }

        self.customizations.insert(
            command_id.to_owned(),
            Some(ShortcutBinding {
                command_id: command_id.to_owned(),
                chord,
                scope,
            }),
        );
        if let Some(def) = self.defaults.get(command_id)
            && def.chord == chord
        {
            self.customizations.remove(command_id);
        }
        RebindResult::Applied
    }

    pub fn remove(&mut self, command_id: &str) -> bool {
        if !self.command_scopes.contains_key(command_id)
            && !self.defaults.contains_key(command_id)
            && !self.customizations.contains_key(command_id)
        {
            return false;
        }
        self.customizations.insert(command_id.to_owned(), None);
        true
    }

    #[must_use]
    pub const fn is_windows_reserved(chord: KeyChord) -> bool {
        chord.virtual_key == vk::F4 && chord.modifiers.contains(KeyModifiers::ALT)
    }

    #[must_use]
    pub fn parse_key_chord(text: &str) -> Option<KeyChord> {
        let value = text.trim();
        if value.is_empty() {
            return None;
        }
        let mut tokens = Vec::new();
        for part in value.split('+') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return None;
            }
            tokens.push(trimmed);
        }
        let (&last, prefix) = tokens.split_last()?;
        let mut modifiers = KeyModifiers::NONE;
        for &tok in prefix {
            let lower = tok.to_ascii_lowercase();
            match lower.as_str() {
                "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
                "shift" => modifiers |= KeyModifiers::SHIFT,
                "alt" => modifiers |= KeyModifiers::ALT,
                _ => return None,
            }
        }
        let key = last.to_ascii_lowercase();
        let virtual_key = if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b.is_ascii_lowercase() || b.is_ascii_digit() {
                u16::from(b.to_ascii_uppercase())
            } else if b == b',' {
                vk::OEM_COMMA
            } else if b == b'\\' {
                vk::OEM_5
            } else {
                0
            }
        } else {
            match key.as_str() {
                "delete" => vk::DELETE,
                "left" => vk::LEFT,
                "right" => vk::RIGHT,
                "up" => vk::UP,
                "down" => vk::DOWN,
                "backspace" => vk::BACK,
                "tab" => vk::TAB,
                "escape" | "esc" => vk::ESCAPE,
                "home" => vk::HOME,
                "end" => vk::END,
                "pageup" | "pgup" => vk::PRIOR,
                "pagedown" | "pgdn" => vk::NEXT,
                "enter" | "return" => vk::RETURN,
                "space" => vk::SPACE,
                "insert" | "ins" => vk::INSERT,
                _ if key.starts_with('f') => {
                    let num: u16 = key[1..].parse().ok()?;
                    if (1..=24).contains(&num) {
                        vk::F1 + num - 1
                    } else {
                        0
                    }
                }
                _ => 0,
            }
        };
        if virtual_key == 0 {
            return None;
        }
        Some(KeyChord {
            virtual_key,
            modifiers,
        })
    }

    pub fn import_legacy(
        &mut self,
        entries: &[(String, String)],
        registry: &CommandRegistry,
        mut log: impl FnMut(&str),
    ) -> bool {
        let mut valid = true;
        for (command_text, binding_text) in entries {
            let descriptor = registry.find(command_text).or_else(|| {
                registry
                    .commands()
                    .iter()
                    .find(|c| c.display_name.eq_ignore_ascii_case(command_text))
            });
            let Some(descriptor) = descriptor else {
                log(&format!(
                    "Ignoring unresolved legacy shortcut command: {command_text}"
                ));
                continue;
            };
            if binding_text.trim().is_empty() {
                self.remove(&descriptor.command_id);
                continue;
            }
            let Some(chord) = Self::parse_key_chord(binding_text) else {
                log(&format!(
                    "Ignoring malformed legacy shortcut binding for: {}",
                    descriptor.command_id
                ));
                valid = false;
                continue;
            };
            if self.rebind(&descriptor.command_id, chord, false) != RebindResult::Applied {
                log(&format!(
                    "Ignoring conflicting legacy shortcut binding for: {}",
                    descriptor.command_id
                ));
                valid = false;
            }
        }
        valid
    }

    pub fn load_json_str(
        &mut self,
        json: &str,
        registry: &CommandRegistry,
        mut log: impl FnMut(&str),
    ) -> bool {
        self.reset_defaults(registry);
        let Ok(doc) = serde_json::from_str::<ShortcutDocumentJson>(json) else {
            log("Shortcut customization file is malformed; defaults restored.");
            self.customizations.clear();
            return false;
        };
        let _ = doc.version;

        let mut seen_commands = HashSet::new();
        let mut bindings = Vec::new();
        let mut unbound_commands = Vec::new();

        for entry in doc.bindings {
            if !seen_commands.insert(entry.command_id.clone()) {
                log("Shortcut customization file is malformed; defaults restored.");
                self.customizations.clear();
                return false;
            }
            let Some(descriptor) = registry.find(&entry.command_id) else {
                log(&format!(
                    "Ignoring unresolved shortcut command: {}",
                    entry.command_id
                ));
                continue;
            };

            if entry.unbound == Some(true) && entry.key.is_none() && entry.modifiers.is_none() {
                unbound_commands.push(entry.command_id);
                continue;
            }

            if let (Some(key), Some(mods_str), None) = (entry.key, entry.modifiers, entry.unbound) {
                let Ok(vk_u16) = u16::try_from(key) else {
                    log("Shortcut customization file is malformed; defaults restored.");
                    self.customizations.clear();
                    return false;
                };
                let Ok(mods) = parse_modifiers(&mods_str) else {
                    log("Shortcut customization file is malformed; defaults restored.");
                    self.customizations.clear();
                    return false;
                };
                let chord = KeyChord::new(vk_u16, mods);
                if !is_valid_chord(chord) {
                    log("Shortcut customization file is malformed; defaults restored.");
                    self.customizations.clear();
                    return false;
                }
                bindings.push((
                    entry.command_id.clone(),
                    ShortcutBinding {
                        command_id: entry.command_id,
                        chord,
                        scope: descriptor.scope,
                    },
                ));
            } else {
                log("Shortcut customization file is malformed; defaults restored.");
                self.customizations.clear();
                return false;
            }
        }

        for id in unbound_commands {
            self.customizations.insert(id, None);
        }
        for (id, binding) in bindings {
            self.customizations.insert(id, Some(binding));
        }

        let effective = self.effective_bindings();
        for left in 0..effective.len() {
            for right in (left + 1)..effective.len() {
                if effective[left].chord == effective[right].chord {
                    log("Shortcut customization file is malformed; defaults restored.");
                    self.customizations.clear();
                    return false;
                }
            }
        }
        true
    }

    /// The text to save when `base` was loaded, `self` edited and `on_disk` is the file as it is
    /// now. Only the commands changed since `base` are written, so that changes by another window
    /// and commands this version does not know stay. `None` when `on_disk` is no valid shortcut file.
    #[must_use]
    pub fn merge_into_json_str(
        &self,
        base: &str,
        on_disk: &str,
        registry: &CommandRegistry,
    ) -> Option<String> {
        let entries_of = |json: &str| {
            serde_json::from_str::<ShortcutDocumentJson>(json)
                .map(|doc| (doc.version, doc.bindings))
        };
        let mut disk = Self::new();
        if !disk.load_json_str(on_disk, registry, |_| {}) {
            return None;
        }
        let (version, on_disk) = entries_of(on_disk).ok()?;
        let mut base_map = Self::new();
        let _ = base_map.load_json_str(base, registry, |_| {});
        let base = entries_of(base).map_or_else(|_| Vec::new(), |(_, entries)| entries);
        let edited = entries_of(&self.save_json_str()?).ok()?.1;
        let write = |bindings| {
            serde_json::to_string_pretty(&ShortcutDocumentJson { version, bindings }).ok()
        };

        let chord_in = |map: &Self, id: &str| map.find_by_command(id).map(|binding| binding.chord);
        let is_changed = |id: &str| {
            let find = |entries: &[ShortcutEntryJson]| {
                entries.iter().find(|entry| entry.command_id == id).cloned()
            };
            if find(&base) == find(&edited) {
                return false;
            }
            // A command that only lost its key to another one keeps the new key that a different
            // window gave it meanwhile.
            let lost = chord_in(&base_map, id).filter(|_| chord_in(self, id).is_none());
            let was_displaced = lost.is_some()
                && chord_in(&disk, id) != lost
                && self
                    .effective_bindings()
                    .iter()
                    .any(|binding| Some(binding.chord) == lost);
            !was_displaced
        };
        let merged_entries: Vec<_> = on_disk
            .iter()
            .filter(|entry| !is_changed(&entry.command_id))
            .chain(edited.iter().filter(|entry| is_changed(&entry.command_id)))
            .cloned()
            .collect();
        let merged = write(merged_entries.clone())?;
        if Self::new().load_json_str(&merged, registry, |_| {}) {
            return Some(merged);
        }
        // Another window gave a key of this one to a different command, which loses it.
        let mut merged = merged_entries;
        for taken in disk
            .effective_bindings()
            .into_iter()
            .filter(|binding| !is_changed(&binding.command_id))
        {
            let mut commands = registry
                .commands()
                .iter()
                .map(|command| &command.command_id);
            let is_wanted = commands.any(|id| {
                is_changed(id)
                    && self
                        .find_by_command(id)
                        .is_some_and(|binding| binding.chord == taken.chord)
            });
            if is_wanted {
                merged.retain(|entry| entry.command_id != taken.command_id);
                merged.push(ShortcutEntryJson {
                    command_id: taken.command_id,
                    key: None,
                    modifiers: None,
                    unbound: Some(true),
                });
            }
        }
        let merged = write(merged)?;
        Self::new()
            .load_json_str(&merged, registry, |_| {})
            .then_some(merged)
    }

    #[must_use]
    pub fn save_json_str(&self) -> Option<String> {
        let bindings: Vec<ShortcutEntryJson> = self
            .customizations
            .iter()
            .map(|(id, custom)| match custom {
                Some(b) => ShortcutEntryJson {
                    command_id: id.clone(),
                    key: Some(u32::from(b.chord.virtual_key)),
                    modifiers: Some(format_modifiers(b.chord.modifiers)),
                    unbound: None,
                },
                None => ShortcutEntryJson {
                    command_id: id.clone(),
                    key: None,
                    modifiers: None,
                    unbound: Some(true),
                },
            })
            .collect();
        let doc = ShortcutDocumentJson {
            version: 1,
            bindings,
        };
        serde_json::to_string_pretty(&doc).ok()
    }
}

#[derive(Debug, Clone)]
pub struct PaletteResult<'a> {
    pub command: &'a CommandDescriptor,
    pub score: i32,
    pub enabled: bool,
    pub shortcut_text: String,
}

fn fuzzy_score(text_value: &str, query_value: &str) -> i32 {
    let text = text_value.to_lowercase();
    let query = query_value.to_lowercase();
    if query.is_empty() {
        return 1;
    }
    if text == query {
        return 10_000;
    }
    if text.starts_with(&query) {
        return 8000 - (text.chars().count() as i32 - query.chars().count() as i32);
    }
    if let Some(sub_byte) = text.find(&query) {
        let prefix_chars: Vec<char> = text[..sub_byte].chars().collect();
        let boundary = prefix_chars.last().is_none_or(|ch| !ch.is_alphanumeric());
        return (if boundary { 6500 } else { 5000 }) - (prefix_chars.len() as i32);
    }

    if query.contains(' ') {
        let mut total = 0i32;
        let mut tokens = 0i32;
        for tok in query.split(' ').filter(|s| !s.is_empty()) {
            let Some(hit_byte) = text.find(tok) else {
                return -1;
            };
            let prefix_chars: Vec<char> = text[..hit_byte].chars().collect();
            let boundary = prefix_chars.last().is_none_or(|ch| !ch.is_alphanumeric());
            total += (if boundary { 2200 } else { 1400 }) - (prefix_chars.len() as i32);
            tokens += 1;
        }
        return if tokens > 0 { total } else { 1 };
    }

    let text_chars: Vec<char> = text.chars().collect();
    let mut text_index = 0usize;
    let mut score = 2000i32;
    let mut previous = -2i32;
    let mut tolerated_typo = false;
    for q_ch in query.chars() {
        let found = text_chars[text_index..]
            .iter()
            .position(|&c| c == q_ch)
            .map(|off| text_index + off);
        let Some(pos) = found else {
            // A single letter that does not occur is not a typo: tolerating it would make
            // every command match.
            if tolerated_typo || query.chars().count() == 1 {
                return -1;
            }
            tolerated_typo = true;
            score -= 500;
            continue;
        };
        if pos == 0 || !text_chars[pos - 1].is_alphanumeric() {
            score += 120;
        }
        if pos as i32 == previous + 1 {
            score += 40;
        }
        score -= (pos - text_index) as i32;
        previous = pos as i32;
        text_index = pos + 1;
    }
    score
}

#[must_use]
pub fn search_commands<'a>(
    registry: &'a CommandRegistry,
    shortcuts: &ShortcutMap,
    context: &CommandContext,
    query: &str,
) -> Vec<PaletteResult<'a>> {
    let mut result = Vec::new();
    for cmd in registry.commands() {
        if cmd.palette_hidden {
            continue;
        }
        let mut score = fuzzy_score(&cmd.display_name, query);
        if score < 0 && !query.is_empty() {
            let combined = format!("{} {}", cmd.category, cmd.display_name);
            let cat_score = fuzzy_score(&combined, query);
            if cat_score >= 0 {
                score = cat_score / 2;
            }
        }
        if score < 0 {
            continue;
        }
        let applicable = cmd
            .applicability
            .intersects(SelectionApplicability::from_kind(context.selection_kind));
        let enabled = applicable && command_enabled(cmd, context);
        let shortcut_text = shortcuts
            .find_by_command(&cmd.command_id)
            .map_or_else(String::new, |b| format_key_chord(b.chord));
        result.push(PaletteResult {
            command: cmd,
            score,
            enabled,
            shortcut_text,
        });
    }
    result.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.enabled.cmp(&left.enabled))
            .then_with(|| left.command.display_name.cmp(&right.command.display_name))
    });
    result
}

#[must_use]
pub fn format_key_chord(chord: KeyChord) -> String {
    let mut result = String::new();
    if chord.modifiers.contains(KeyModifiers::CONTROL) {
        result.push_str("Ctrl+");
    }
    if chord.modifiers.contains(KeyModifiers::SHIFT) {
        result.push_str("Shift+");
    }
    if chord.modifiers.contains(KeyModifiers::ALT) {
        result.push_str("Alt+");
    }
    match chord.virtual_key {
        k @ 0x41..=0x5A | k @ 0x30..=0x39 => result.push(char::from(k as u8)),
        vk::DELETE => result.push_str("Delete"),
        k @ vk::F1..=vk::F24 => result.push_str(&format!("F{}", k - vk::F1 + 1)),
        vk::LEFT => result.push_str("Left"),
        vk::RIGHT => result.push_str("Right"),
        vk::UP => result.push_str("Up"),
        vk::DOWN => result.push_str("Down"),
        vk::HOME => result.push_str("Home"),
        vk::END => result.push_str("End"),
        vk::PRIOR => result.push_str("PageUp"),
        vk::NEXT => result.push_str("PageDown"),
        vk::BACK => result.push_str("Backspace"),
        vk::TAB => result.push_str("Tab"),
        vk::ESCAPE => result.push_str("Esc"),
        vk::RETURN => result.push_str("Enter"),
        vk::SPACE => result.push_str("Space"),
        vk::INSERT => result.push_str("Insert"),
        vk::OEM_COMMA => result.push(','),
        vk::OEM_5 => result.push('\\'),
        other => result.push_str(&format!("Key {other}")),
    }
    result
}

#[must_use]
pub fn command_display_glyph(command_id: &str) -> &'static str {
    match command_id {
        "navigation.back" => "\u{E76B}",
        "navigation.forward" => "\u{E76C}",
        "navigation.home" => "\u{E80F}",
        "navigation.up" => "\u{E70E}",
        "navigation.refresh" => "\u{E72C}",
        "navigation.new-tab" => "\u{E8A7}",
        "navigation.close-tab" => "\u{E8BB}",
        "navigation.add-bookmark" => "\u{E734}",
        "navigation.duplicate-tab" | "file.copy" | "file.duplicate" => "\u{E8C8}",
        "navigation.toggle-sidebar" => "\u{E700}",
        "navigation.toggle-dual-pane" => "\u{E89F}",
        "view.toggle-details-pane" => "\u{E8A0}",
        "view.mode.columns" => "\u{E8F1}",
        "view.mode.details" => "\u{E8FD}",
        "view.mode.grid" => "\u{E80A}",
        "view.sort-menu" => "\u{E8CB}",
        "view.toggle-hidden" => "\u{ED1A}",
        "view.quick-filter" => "\u{E71C}",
        "view.quick-look" => "\u{E890}",
        "selection.select-all" => "\u{E73E}",
        "search.focus" => "\u{E721}",
        "storage.analyze" => "\u{E9D2}",
        "app.toggle-theme" => "\u{E793}",
        "app.settings" => "\u{E713}",
        "app.export-diagnostics" => "\u{E9F5}",
        "app.forget-unavailable-drive" => "\u{E74C}",
        "app.last-operation-errors" => "\u{E783}",
        "file.new-folder" => "\u{E8F4}",
        "file.new-file" => "\u{E8A5}",
        "file.cut" => "\u{E8C6}",
        "file.paste" => "\u{E77F}",
        "file.rename" | "file.batch-rename" => "\u{E70F}",
        "file.compress-zip" => "\u{E7B8}",
        "file.extract-here" | "item.open-containing-folder" | "item.reveal-in-explorer" => {
            "\u{E8B7}"
        }
        "file.delete" | "file.delete-permanently" => "\u{E74D}",
        "file.undo" => "\u{E7A7}",
        "item.open" => "\u{E8E5}",
        "item.open-terminal" => "\u{E756}",
        "item.properties" => "\u{E946}",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_press_runs_the_command_the_user_left_on_it() {
        let mut registry = CommandRegistry::new();
        assert!(register_baseline_commands(&mut registry, &|_| {
            noop_handler()
        }));
        let mut map = ShortcutMap::new();
        map.reset_defaults(&registry);
        let ctrl = |key: u8| KeyChord::new(key.into(), KeyModifiers::CONTROL);
        let ctrl_shift =
            |key: u8| KeyChord::new(key.into(), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let plain = |key: u16| KeyChord::new(key, KeyModifiers::NONE);

        for (chord, in_edit, expected) in [
            (ctrl(b'T'), false, Some("navigation.new-tab")),
            (ctrl_shift(b'T'), false, Some("navigation.reopen-tab")),
            (ctrl(b'K'), true, Some("app.command-palette")),
            (ctrl(b'E'), false, Some("search.focus")),
            (plain(vk::F4), true, Some("navigation.focus-path")),
            (ctrl(b'N'), false, Some("file.new_window")),
            (ctrl(b'Y'), false, Some("edit.redo")),
            (ctrl(b'Y'), true, None),
            (ctrl(b'C'), false, Some("file.copy")),
            (ctrl(b'C'), true, None),
            (plain(vk::DELETE), true, None),
            (plain(vk::F5), true, Some("navigation.refresh")),
            (
                KeyChord::new(vk::F4, KeyModifiers::ALT),
                false,
                None, // closes the window
            ),
            (
                KeyChord::new(vk::SPACE, KeyModifiers::ALT),
                false,
                None, // opens the window menu
            ),
        ] {
            assert_eq!(
                map.command_for_key(chord, in_edit, false),
                expected,
                "{chord:?} in_edit={in_edit}"
            );
        }

        assert!(map.remove("navigation.reopen-tab"));
        assert_eq!(map.command_for_key(ctrl_shift(b'T'), false, false), None);
        assert!(map.remove("search.focus"));
        assert_eq!(map.command_for_key(ctrl(b'E'), false, false), None);
        assert_eq!(map.command_for_key(ctrl(b'F'), false, false), None);
        // A key given to another command wins over its built-in meaning.
        assert_eq!(
            map.rebind("file.duplicate", ctrl(b'K'), false),
            RebindResult::Applied
        );
        assert_eq!(
            map.command_for_key(ctrl(b'K'), false, false),
            Some("file.duplicate")
        );
        assert_eq!(map.command_for_key(ctrl(b'K'), true, false), None);

        let ctrl_alt_e = KeyChord::new(b'E'.into(), KeyModifiers::CONTROL | KeyModifiers::ALT);
        assert_eq!(
            map.rebind("item.open", ctrl_alt_e, false),
            RebindResult::Applied
        );
        assert_eq!(
            map.command_for_key(ctrl_alt_e, false, false),
            Some("item.open")
        );
        assert_eq!(map.command_for_key(ctrl_alt_e, false, true), None);
    }

    #[test]
    fn baseline_commands_shortcut_map_and_palette_search() {
        let mut reg = CommandRegistry::new();
        assert!(register_baseline_commands(&mut reg, &|_| noop_handler()));
        assert_eq!(reg.commands().len(), 54);

        let ctx_non_browse = CommandContext {
            browse_workspace: false,
            ..Default::default()
        };
        let paste = reg.find("file.paste").unwrap();
        assert!(!command_enabled(paste, &ctx_non_browse));

        let mut shortcuts = ShortcutMap::new();
        shortcuts.reset_defaults(&reg);
        let ctrl_p = KeyChord::new(b'P' as u16, KeyModifiers::CONTROL);
        assert_eq!(
            shortcuts
                .find_by_chord(ctrl_p, ShortcutScope::Global)
                .map(|b| b.command_id.as_str()),
            Some("app.command-palette")
        );

        assert_eq!(
            shortcuts.rebind(
                "file.copy",
                KeyChord::new(b'Q' as u16, KeyModifiers::CONTROL),
                false
            ),
            RebindResult::Applied
        );
        let json = shortcuts.save_json_str().unwrap();
        let mut reloaded = ShortcutMap::new();
        assert!(reloaded.load_json_str(&json, &reg, |_| {}));
        assert_eq!(
            reloaded.find_by_command("file.copy").unwrap().chord,
            KeyChord::new(b'Q' as u16, KeyModifiers::CONTROL)
        );

        // Duplicate commandId rejected.
        let dup_json = r#"{"version":1,"bindings":[{"commandId":"file.copy","unbound":true},{"commandId":"file.copy","unbound":true}]}"#;
        assert!(!reloaded.load_json_str(dup_json, &reg, |_| {}));

        // palette_hidden excludes legacy alias.
        let results = search_commands(
            &reg,
            &shortcuts,
            &CommandContext::default(),
            "Toggle Dual Pane",
        );
        assert_eq!(
            results
                .iter()
                .filter(|r| r.command.command_id == "navigation.toggle-column-view")
                .count(),
            0
        );
        assert_eq!(command_display_glyph("app.settings"), "\u{E713}");
    }

    #[test]
    fn a_letter_that_no_name_contains_matches_nothing() {
        assert!(fuzzy_score("Copy", "z") < 0);
        assert!(fuzzy_score("Copy", "p") > 0);
        // Longer queries still forgive one letter.
        assert!(fuzzy_score("Copy", "copz") > 0);
    }
}

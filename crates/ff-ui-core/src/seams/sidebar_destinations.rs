//! Sidebar product-map ordering & tool-vs-filesystem classification (`SidebarDestinations.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarDestinationKind {
    Home,
    Search,
    Storage,
    Section,
    Drive,
    KnownFolder,
    Bookmark,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarDestination {
    pub kind: SidebarDestinationKind,
    pub label: String,
    pub path: String,
}

#[must_use]
pub const fn sidebar_destination_is_tool(kind: SidebarDestinationKind) -> bool {
    matches!(
        kind,
        SidebarDestinationKind::Home
            | SidebarDestinationKind::Search
            | SidebarDestinationKind::Storage
    )
}

#[must_use]
pub const fn sidebar_destination_is_filesystem(kind: SidebarDestinationKind) -> bool {
    matches!(
        kind,
        SidebarDestinationKind::Drive
            | SidebarDestinationKind::KnownFolder
            | SidebarDestinationKind::Bookmark
    )
}

#[must_use]
pub fn sidebar_destination_treat_as_unavailable(dest: &SidebarDestination) -> bool {
    dest.path.is_empty() && !sidebar_destination_is_tool(dest.kind)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarDestinationInput {
    pub drives: Vec<(String, String)>,
    pub known_folders: Vec<(String, String)>,
    pub bookmarks: Vec<(String, String)>,
    pub drives_collapsed: bool,
    pub known_folders_collapsed: bool,
    pub bookmarks_collapsed: bool,
}

#[must_use]
pub fn build_sidebar_destinations(input: &SidebarDestinationInput) -> Vec<SidebarDestination> {
    let mut rows = vec![
        SidebarDestination {
            kind: SidebarDestinationKind::Home,
            label: "Home".to_owned(),
            path: String::new(),
        },
        SidebarDestination {
            kind: SidebarDestinationKind::Search,
            label: "Fast Search".to_owned(),
            path: String::new(),
        },
        SidebarDestination {
            kind: SidebarDestinationKind::Storage,
            label: "Storage Analysis".to_owned(),
            path: String::new(),
        },
        SidebarDestination {
            kind: SidebarDestinationKind::Section,
            label: "Drives".to_owned(),
            path: String::new(),
        },
    ];
    if !input.drives_collapsed {
        for (path, label) in &input.drives {
            rows.push(SidebarDestination {
                kind: SidebarDestinationKind::Drive,
                label: label.clone(),
                path: path.clone(),
            });
        }
    }
    rows.push(SidebarDestination {
        kind: SidebarDestinationKind::Section,
        label: "Known Folders".to_owned(),
        path: String::new(),
    });
    if !input.known_folders_collapsed {
        for (path, label) in &input.known_folders {
            rows.push(SidebarDestination {
                kind: SidebarDestinationKind::KnownFolder,
                label: label.clone(),
                path: path.clone(),
            });
        }
    }
    rows.push(SidebarDestination {
        kind: SidebarDestinationKind::Section,
        label: "Bookmarks".to_owned(),
        path: String::new(),
    });
    if !input.bookmarks_collapsed {
        for (path, label) in &input.bookmarks {
            rows.push(SidebarDestination {
                kind: SidebarDestinationKind::Bookmark,
                label: label.clone(),
                path: path.clone(),
            });
        }
    }
    rows
}

//! Extension-based file categorization matching `CategoryEngine.h/.cpp`.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_ne_bytes(chunk);
            h = (h.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CategoryDefinition {
    pub id: String,
    pub display_name: String,
    /// Lowercase extensions with leading dot (e.g. `.mp4`).
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CategoryMatch {
    pub category_id: String,
    pub category_name: String,
    pub matched: bool,
}

#[derive(Debug, Clone)]
pub struct CategoryEngine {
    categories: Vec<CategoryDefinition>,
    extension_to_category: FastHashMap<String, usize>,
    id_to_category: FastHashMap<String, usize>,
    uncategorized_id: String,
}

impl Default for CategoryEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CategoryEngine {
    #[must_use]
    pub fn new() -> Self {
        let mut engine = Self {
            categories: Vec::new(),
            extension_to_category: FastHashMap::default(),
            id_to_category: FastHashMap::default(),
            uncategorized_id: ".ff-uncategorized".to_owned(),
        };
        engine.load_defaults();
        engine
    }

    pub fn load_defaults(&mut self) {
        self.categories.clear();
        self.extension_to_category.clear();
        self.id_to_category.clear();

        let defaults: &[(&str, &str, &[&str])] = &[
            (
                "video",
                "Video",
                &[
                    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg",
                ],
            ),
            (
                "audio",
                "Audio",
                &[
                    "mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus", "aiff",
                ],
            ),
            (
                "image",
                "Image",
                &[
                    "jpg", "jpeg", "png", "bmp", "gif", "tiff", "tif", "webp", "ico", "svg",
                    "heic", "avif",
                ],
            ),
            (
                "document",
                "Document",
                &[
                    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf",
                    "txt", "md",
                ],
            ),
            (
                "archive",
                "Archive",
                &[
                    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "cab", "zst",
                ],
            ),
            (
                "executable",
                "Executable",
                &["exe", "dll", "msi", "bat", "cmd", "ps1", "com", "scr"],
            ),
            (
                "development",
                "Development",
                &[
                    "cpp", "c", "h", "hpp", "py", "js", "ts", "tsx", "jsx", "java", "cs", "go",
                    "rs", "rb", "php", "swift", "kt", "sql", "json", "xml", "yaml", "yml", "toml",
                ],
            ),
            (
                "vm-image",
                "VM Image",
                &["vhd", "vhdx", "vmdk", "qcow2", "vdi", "ova", "ovf"],
            ),
            (
                "game",
                "Game",
                &[
                    "rom", "bin", "cue", "gba", "nds", "sfc", "smc", "n64", "z64", "v64", "pak",
                    "wad",
                ],
            ),
        ];

        for &(id, name, exts) in defaults {
            let mut normalized = Vec::with_capacity(exts.len());
            for &ext in exts {
                let mut lower = ext.to_lowercase();
                if !lower.starts_with('.') {
                    lower.insert(0, '.');
                }
                normalized.push(lower);
            }
            self.categories.push(CategoryDefinition {
                id: id.to_owned(),
                display_name: name.to_owned(),
                extensions: normalized,
            });
        }
        self.rebuild_extension_index();
    }

    pub fn load_from_settings(&mut self, categories: &[(String, String)]) -> bool {
        self.categories.clear();
        self.extension_to_category.clear();
        self.id_to_category.clear();

        for (name, exts) in categories {
            let mut def = CategoryDefinition {
                id: name.clone(),
                display_name: name.clone(),
                extensions: Vec::new(),
            };
            for ext in exts.split(';') {
                if !ext.is_empty() {
                    let mut lower = ext.to_lowercase();
                    if !lower.starts_with('.') {
                        lower.insert(0, '.');
                    }
                    def.extensions.push(lower);
                }
            }
            if !def.extensions.is_empty() {
                self.categories.push(def);
            }
        }

        self.rebuild_extension_index();
        if self.categories.is_empty() {
            self.load_defaults();
        }
        true
    }

    pub fn set_categories(&mut self, categories: Vec<CategoryDefinition>) {
        self.categories = categories;
        self.rebuild_extension_index();
    }

    fn rebuild_extension_index(&mut self) {
        self.extension_to_category.clear();
        self.id_to_category.clear();
        for (idx, cat) in self.categories.iter().enumerate() {
            self.id_to_category.entry(cat.id.clone()).or_insert(idx);
            for ext in &cat.extensions {
                self.extension_to_category.insert(ext.clone(), idx);
            }
        }
        let mut uncat = ".ff-uncategorized".to_owned();
        while self.id_to_category.contains_key(&uncat) {
            uncat.push('_');
        }
        self.uncategorized_id = uncat;
    }

    #[must_use]
    pub fn save_to_settings(&self) -> Vec<(String, String)> {
        self.categories
            .iter()
            .map(|cat| (cat.id.clone(), cat.extensions.join(";")))
            .collect()
    }

    #[must_use]
    pub fn get_categories(&self) -> &[CategoryDefinition] {
        &self.categories
    }

    #[inline]
    fn match_category_index(&self, file_name: &str) -> Option<usize> {
        let bytes_all = file_name.as_bytes();
        let dot = bytes_all.iter().rposition(|&b| b == b'.')?;
        if dot + 1 >= bytes_all.len() {
            return None;
        }
        let raw_ext = &file_name[dot..];
        let bytes = raw_ext.as_bytes();
        if bytes.len() <= 32 && bytes.is_ascii() {
            let mut stack_buf = [0u8; 32];
            let mut has_upper = false;
            for (dst, &src) in stack_buf.iter_mut().zip(bytes.iter()) {
                let lower = src.to_ascii_lowercase();
                has_upper |= lower != src;
                *dst = lower;
            }
            if !has_upper {
                return self.extension_to_category.get(raw_ext).copied();
            }
            let ext_lower = std::str::from_utf8(&stack_buf[..bytes.len()]).ok()?;
            return self.extension_to_category.get(ext_lower).copied();
        }
        let ext_lower = raw_ext.to_lowercase();
        self.extension_to_category.get(&ext_lower).copied()
    }

    #[must_use]
    pub fn match_file(&self, file_name: &str) -> CategoryMatch {
        let Some(idx) = self.match_category_index(file_name) else {
            return CategoryMatch::default();
        };
        let cat = &self.categories[idx];
        CategoryMatch {
            category_id: cat.id.clone(),
            category_name: cat.display_name.clone(),
            matched: true,
        }
    }

    #[must_use]
    pub fn matches(&self, file_name: &str, category_id: &str) -> bool {
        if category_id.is_empty() {
            return true;
        }
        if let Some(idx) = self.match_category_index(file_name) {
            return self.categories[idx].id == category_id;
        }
        (category_id == "other" || category_id == self.uncategorized_id)
            && !self.id_to_category.contains_key(category_id)
    }

    #[must_use]
    pub fn uncategorized_filter_id(&self) -> String {
        self.uncategorized_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ascii_mixed_case_long_and_uncategorized() {
        let engine = CategoryEngine::new();
        assert!(engine.matches("src/main.RS", "development"));
        assert!(engine.matches("src/main.rs", "development"));
        assert!(!engine.matches("src/main.rs", "video"));
        assert!(engine.matches("movie.MP4", "video"));
        assert!(engine.matches("unknown.xyz", "other"));
        assert!(engine.matches("unknown.xyz", &engine.uncategorized_filter_id()));
        assert!(!engine.matches("movie.mp4", "other"));
        assert!(engine.matches("no_ext", "other"));
        assert!(engine.matches("trailing_dot.", "other"));
        assert!(engine.matches(
            "file.very_long_extension_beyond_thirty_two_bytes_long",
            "other"
        ));
        assert!(engine.matches("any.rs", ""));
        let m = engine.match_file("PHOTO.PNG");
        assert!(m.matched);
        assert_eq!(m.category_id, "image");
        assert_eq!(m.category_name, "Image");
    }
}

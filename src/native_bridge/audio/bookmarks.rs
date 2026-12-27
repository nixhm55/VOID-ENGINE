//! Persistent macOS Security-Scoped Bookmarks for audio files and folders.
//!
//! Uses the Objective-C runtime directly (`objc_getClass` / `sel_registerName` /
//! `objc_msgSend`) so both `aarch64-apple-darwin` and `x86_64-apple-darwin`
//! universal CI builds link identically with zero extra C/Obj-C archive symbols.

use super::storage;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
pub(crate) struct BookmarkStore {
    pub(crate) entries: BTreeMap<String, String>,
}

impl BookmarkStore {
    pub(crate) fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<BookmarkStore>(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save_to(&self, path: &Path) -> Result<(), String> {
        let encoded = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize bookmarks: {e}"))?;
        storage::atomic_write_string(path, &encoded)
    }

    pub(crate) fn insert(&mut self, path: &str, bookmark_b64: String) {
        let key = normalize_bookmark_key(path);
        if !key.is_empty() && !bookmark_b64.is_empty() {
            self.entries.insert(key, bookmark_b64);
        }
    }

    /// Finds the exact matching bookmark key or the longest ancestor directory key
    /// covering `target_path`.
    pub(crate) fn find_matching_key(&self, target_path: &str) -> Option<String> {
        let target = normalize_bookmark_key(target_path);
        if self.entries.contains_key(&target) {
            return Some(target);
        }
        let target_p = Path::new(&target);
        let mut best: Option<&String> = None;
        for ancestor in target_p.ancestors().skip(1) {
            let anc_str = ancestor.to_string_lossy();
            if anc_str.is_empty() {
                continue;
            }
            if let Some((key, _)) = self.entries.get_key_value(anc_str.as_ref()) {
                if best.is_none_or(|cur| key.len() > cur.len()) {
                    best = Some(key);
                }
            }
        }
        best.cloned()
    }
}

fn normalize_bookmark_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    let mut s = p.to_string_lossy().into_owned();
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

#[cfg(target_os = "macos")]
struct ActiveBookmarkCache {
    store: BookmarkStore,
    loaded: bool,
    /// Paths whose `startAccessingSecurityScopedResource` has already been started this session.
    started: std::collections::HashSet<String>,
}

#[cfg(target_os = "macos")]
static CACHE: OnceLock<Mutex<ActiveBookmarkCache>> = OnceLock::new();

#[cfg(target_os = "macos")]
fn cache() -> &'static Mutex<ActiveBookmarkCache> {
    CACHE.get_or_init(|| {
        let path = storage::bookmarks_file_path();
        let store = BookmarkStore::load_from(&path);
        Mutex::new(ActiveBookmarkCache {
            store,
            loaded: true,
            started: std::collections::HashSet::new(),
        })
    })
}

/// Restores all persisted Security-Scoped Bookmarks on app launch so previously
/// imported songs play immediately after `Cmd + Q` without `os error 1`.
pub(crate) fn restore_all_bookmarks() {
    #[cfg(target_os = "macos")]
    {
        let Ok(mut guard) = cache().lock() else {
            return;
        };
        if !guard.loaded {
            guard.store = BookmarkStore::load_from(&storage::bookmarks_file_path());
            guard.loaded = true;
        }
        let entries: Vec<(String, String)> = guard
            .store
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut refreshed = false;
        for (key, b64) in entries {
            if guard.started.contains(&key) {
                continue;
            }
            if let Some(stale_refresh) = macos::resolve_and_start(&b64) {
                guard.started.insert(key.clone());
                if let Some(new_b64) = stale_refresh {
                    guard.store.insert(&key, new_b64);
                    refreshed = true;
                }
            }
        }
        if refreshed {
            let _ = guard.store.save_to(&storage::bookmarks_file_path());
        }
    }
}

/// Creates and persists Security-Scoped Bookmarks for `path` (and its parent directory
/// when `path` is a file). Safe no-op on non-macOS platforms.
pub(crate) fn record_bookmark(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let mut targets: Vec<PathBuf> = vec![path.to_path_buf()];
        if path.is_file() {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && parent != Path::new("/") {
                    targets.push(parent.to_path_buf());
                }
            }
        }
        let Ok(mut guard) = cache().lock() else {
            return;
        };
        let mut changed = false;
        for target in targets {
            let key = normalize_bookmark_key(&target.to_string_lossy());
            if key.is_empty() {
                continue;
            }
            if let Some(b64) = macos::create_bookmark_b64(&target) {
                guard.store.insert(&key, b64);
                guard.started.insert(key);
                changed = true;
            }
        }
        if changed {
            let _ = guard.store.save_to(&storage::bookmarks_file_path());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
}

/// Records persistent Security-Scoped Bookmarks for a batch of selected or dropped paths.
pub(crate) fn record_bookmarks_for_paths(paths: &[String]) {
    #[cfg(target_os = "macos")]
    {
        let mut unique_parents = std::collections::HashSet::new();
        let mut targets: Vec<PathBuf> = Vec::with_capacity(paths.len() * 2);
        for raw in paths {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                continue;
            }
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                if let Some(parent) = p.parent() {
                    let key = parent.to_string_lossy().into_owned();
                    if !key.is_empty() && parent != Path::new("/") && unique_parents.insert(key) {
                        targets.push(parent.to_path_buf());
                    }
                }
            }
            targets.push(p);
        }
        if targets.is_empty() {
            return;
        }
        let Ok(mut guard) = cache().lock() else {
            return;
        };
        let mut changed = false;
        for target in targets {
            let key = normalize_bookmark_key(&target.to_string_lossy());
            if key.is_empty() {
                continue;
            }
            if let Some(b64) = macos::create_bookmark_b64(&target) {
                guard.store.insert(&key, b64);
                guard.started.insert(key);
                changed = true;
            }
        }
        if changed {
            let _ = guard.store.save_to(&storage::bookmarks_file_path());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = paths;
}

/// Ensures Security-Scoped Bookmark access is active for `path` (matching the exact
/// path or its longest bookmarked ancestor directory). Returns `true` if a bookmark
/// was matched and active (or on non-macOS platforms where bookmarks are not needed).
pub(crate) fn ensure_access_for_path(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let raw = path.to_string_lossy();
        let Ok(mut guard) = cache().lock() else {
            return false;
        };
        let Some(key) = guard.store.find_matching_key(&raw) else {
            return false;
        };
        if guard.started.contains(&key) {
            return true;
        }
        let Some(b64) = guard.store.entries.get(&key).cloned() else {
            return false;
        };
        if let Some(stale_refresh) = macos::resolve_and_start(&b64) {
            guard.started.insert(key.clone());
            if let Some(new_b64) = stale_refresh {
                guard.store.insert(&key, new_b64);
                let _ = guard.store.save_to(&storage::bookmarks_file_path());
            }
            true
        } else {
            false
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        true
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        ffi::{c_char, c_void, CStr, CString},
        mem,
        path::Path,
        ptr,
    };

    type Object = *mut c_void;
    type Selector = *mut c_void;

    // NSURLBookmarkCreationWithSecurityScope = 1 << 11 (2048)
    // NSURLBookmarkCreationSecurityScopeAllowOnlyReadAccess = 1 << 12 (4096)
    const BOOKMARK_CREATE_SECURITY_SCOPE: usize = 1 << 11;
    // NSURLBookmarkResolutionWithSecurityScope = 1 << 10 (1024)
    const BOOKMARK_RESOLVE_SECURITY_SCOPE: usize = 1 << 10;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Object;
        fn sel_registerName(name: *const c_char) -> Selector;
        fn objc_msgSend();
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    pub(super) fn create_bookmark_b64(path: &Path) -> Option<String> {
        let path_str = path.to_str()?;
        unsafe {
            let url = file_url(path_str)?;
            // Try Security-Scoped Bookmark first (required under App Sandbox).
            let mut data = bookmark_data_for_url(url, BOOKMARK_CREATE_SECURITY_SCOPE);
            // Fall back to standard bookmark data on non-sandboxed builds.
            if data.is_null() {
                data = bookmark_data_for_url(url, 0);
            }
            if data.is_null() {
                return None;
            }
            let b64_ns = send_object_usize_arg(data, sel(c"base64EncodedStringWithOptions:"), 0);
            let b64 = nsstring_to_string(b64_ns);
            if b64.is_empty() {
                None
            } else {
                Some(b64)
            }
        }
    }

    /// Resolves a base64-encoded bookmark and calls `startAccessingSecurityScopedResource`.
    /// Returns `Some(Some(new_b64))` if stale and refreshed, `Some(None)` if valid and active,
    /// or `None` if resolution failed.
    pub(super) fn resolve_and_start(b64: &str) -> Option<Option<String>> {
        unsafe {
            let b64_ns = nsstring(b64)?;
            let data_cls = objc_getClass(c"NSData".as_ptr());
            if data_cls.is_null() {
                return None;
            }
            let alloc = send_object(data_cls, sel(c"alloc"));
            let data = send_object_arg_usize(
                alloc,
                sel(c"initWithBase64EncodedString:options:"),
                b64_ns,
                0,
            );
            if data.is_null() {
                return None;
            }

            let mut is_stale: i8 = 0;
            let mut err: Object = ptr::null_mut();
            let mut url = resolve_bookmark_url(
                data,
                BOOKMARK_RESOLVE_SECURITY_SCOPE,
                &mut is_stale,
                &mut err,
            );
            if url.is_null() {
                is_stale = 0;
                err = ptr::null_mut();
                url = resolve_bookmark_url(data, 0, &mut is_stale, &mut err);
            }
            send_void(data, sel(c"release"));
            if url.is_null() {
                return None;
            }

            // Retain access for the session lifetime (on non-sandboxed builds returns NO safely).
            let _ = send_bool(url, sel(c"startAccessingSecurityScopedResource"));

            let refreshed = if is_stale != 0 {
                let mut new_data = bookmark_data_for_url(url, BOOKMARK_CREATE_SECURITY_SCOPE);
                if new_data.is_null() {
                    new_data = bookmark_data_for_url(url, 0);
                }
                if !new_data.is_null() {
                    let new_b64_ns =
                        send_object_usize_arg(new_data, sel(c"base64EncodedStringWithOptions:"), 0);
                    let s = nsstring_to_string(new_b64_ns);
                    if s.is_empty() { None } else { Some(s) }
                } else {
                    None
                }
            } else {
                None
            };

            Some(refreshed)
        }
    }

    unsafe fn file_url(path: &str) -> Option<Object> {
        let cls = objc_getClass(c"NSURL".as_ptr());
        if cls.is_null() {
            return None;
        }
        let s = nsstring(path)?;
        let url = send_object_arg(cls, sel(c"fileURLWithPath:"), s);
        send_void(s, sel(c"release"));
        if url.is_null() {
            None
        } else {
            Some(url)
        }
    }

    unsafe fn bookmark_data_for_url(url: Object, options: usize) -> Object {
        let mut err: Object = ptr::null_mut();
        let func: unsafe extern "C" fn(Object, Selector, usize, Object, Object, *mut Object) -> Object =
            mem::transmute(objc_msgSend as *const ());
        func(
            url,
            sel(c"bookmarkDataWithOptions:includingResourceValuesForKeys:relativeToURL:error:"),
            options,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut err,
        )
    }

    unsafe fn resolve_bookmark_url(
        data: Object,
        options: usize,
        is_stale: *mut i8,
        err: *mut Object,
    ) -> Object {
        let cls = objc_getClass(c"NSURL".as_ptr());
        if cls.is_null() {
            return ptr::null_mut();
        }
        let func: unsafe extern "C" fn(
            Object,
            Selector,
            Object,
            usize,
            Object,
            *mut i8,
            *mut Object,
        ) -> Object = mem::transmute(objc_msgSend as *const ());
        func(
            cls,
            sel(c"URLByResolvingBookmarkData:options:relativeToURL:bookmarkDataIsStale:error:"),
            data,
            options,
            ptr::null_mut(),
            is_stale,
            err,
        )
    }

    unsafe fn nsstring(value: &str) -> Option<Object> {
        let cls = objc_getClass(c"NSString".as_ptr());
        if cls.is_null() {
            return None;
        }
        let cstr = CString::new(value).ok()?;
        let allocated = send_object(cls, sel(c"alloc"));
        if allocated.is_null() {
            return None;
        }
        let s = send_object_arg(allocated, sel(c"initWithUTF8String:"), cstr.as_ptr() as Object);
        if s.is_null() {
            None
        } else {
            Some(s)
        }
    }

    unsafe fn nsstring_to_string(obj: Object) -> String {
        if obj.is_null() {
            return String::new();
        }
        let utf8 = send_object(obj, sel(c"UTF8String"));
        if utf8.is_null() {
            return String::new();
        }
        CStr::from_ptr(utf8 as *const c_char)
            .to_string_lossy()
            .into_owned()
    }

    unsafe fn sel(name: &CStr) -> Selector {
        sel_registerName(name.as_ptr())
    }

    unsafe fn send_object(receiver: Object, selector: Selector) -> Object {
        let f: unsafe extern "C" fn(Object, Selector) -> Object =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector)
    }

    unsafe fn send_object_arg(receiver: Object, selector: Selector, arg: Object) -> Object {
        let f: unsafe extern "C" fn(Object, Selector, Object) -> Object =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector, arg)
    }

    unsafe fn send_object_usize_arg(receiver: Object, selector: Selector, arg: usize) -> Object {
        let f: unsafe extern "C" fn(Object, Selector, usize) -> Object =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector, arg)
    }

    unsafe fn send_object_arg_usize(
        receiver: Object,
        selector: Selector,
        arg1: Object,
        arg2: usize,
    ) -> Object {
        let f: unsafe extern "C" fn(Object, Selector, Object, usize) -> Object =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector, arg1, arg2)
    }

    unsafe fn send_void(receiver: Object, selector: Selector) {
        let f: unsafe extern "C" fn(Object, Selector) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector);
    }

    unsafe fn send_bool(receiver: Object, selector: Selector) -> i8 {
        let f: unsafe extern "C" fn(Object, Selector) -> i8 =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, selector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_store_round_trips_and_matches_longest_ancestor() {
        let root = std::env::temp_dir().join(format!("void-bookmarks-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file_path = root.join("bookmarks.json");

        let mut store = BookmarkStore::default();
        store.insert("/Users/test/Music/", "Ym9va21hcmsx".to_string());
        store.insert("/Users/test/Music/Atmos", "Ym9va21hcmsy".to_string());
        store.insert(
            "/Users/test/Music/Atmos/01 - Come Together.mka",
            "Ym9va21hcmsz".to_string(),
        );
        store.save_to(&file_path).expect("save bookmarks");

        let loaded = BookmarkStore::load_from(&file_path);
        assert_eq!(loaded, store);

        // Exact match wins
        assert_eq!(
            loaded.find_matching_key("/Users/test/Music/Atmos/01 - Come Together.mka").as_deref(),
            Some("/Users/test/Music/Atmos/01 - Come Together.mka")
        );
        // Longest ancestor directory wins for sibling files
        assert_eq!(
            loaded.find_matching_key("/Users/test/Music/Atmos/02 - Something.mka").as_deref(),
            Some("/Users/test/Music/Atmos")
        );
        // Shorter ancestor still matches deeper unrelated subfolder
        assert_eq!(
            loaded.find_matching_key("/Users/test/Music/FLAC/track.flac").as_deref(),
            Some("/Users/test/Music")
        );
        // Unrelated path returns None
        assert!(loaded.find_matching_key("/tmp/other.mp3").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}

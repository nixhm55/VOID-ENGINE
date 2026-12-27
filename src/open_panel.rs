//! Powerbox folder selection for the sandboxed macOS build.
//!
//! Under App Sandbox a process can only see the filesystem through the system
//! Powerbox. `NSOpenPanel` is that door: the panel runs out of process, the
//! person picks a folder, and macOS hands this process a sandbox extension for
//! exactly that folder. Nothing else becomes readable.

use std::{
    ffi::{c_char, c_void, CStr, CString},
    mem, ptr,
};

type Object = *mut c_void;
type Selector = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Object;
    fn sel_registerName(name: *const c_char) -> Selector;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

const NS_MODAL_RESPONSE_OK: isize = 1;

#[cfg(feature = "filesystem")]
pub(crate) fn pick_folder(message: &str) -> Option<String> {
    pick_folder_at(message, None)
}

#[cfg(any(feature = "filesystem", feature = "audio"))]
pub(crate) fn pick_folder_at(message: &str, suggested_dir: Option<&str>) -> Option<String> {
    unsafe {
        let class = objc_getClass(c"NSOpenPanel".as_ptr());
        if class.is_null() {
            return None;
        }
        let panel = send_object(class, selector(c"openPanel"));
        if panel.is_null() {
            return None;
        }

        // A folder picker, single selection, and the system may offer the
        // "New Folder" button. Files are never returned by this panel.
        send_bool_arg(panel, selector(c"setCanChooseFiles:"), 0);
        send_bool_arg(panel, selector(c"setCanChooseDirectories:"), 1);
        send_bool_arg(panel, selector(c"setAllowsMultipleSelection:"), 0);
        send_bool_arg(panel, selector(c"setCanCreateDirectories:"), 1);
        send_bool_arg(panel, selector(c"setResolvesAliases:"), 1);
        send_bool_arg(panel, selector(c"setShowsHiddenFiles:"), 0);

        if let Some(dir) = suggested_dir.map(str::trim).filter(|s| !s.is_empty()) {
            let url_cls = objc_getClass(c"NSURL".as_ptr());
            if !url_cls.is_null() {
                let dir_ns = nsstring(dir);
                if !dir_ns.is_null() {
                    let dir_url = send_object_arg(url_cls, selector(c"fileURLWithPath:"), dir_ns);
                    if !dir_url.is_null() {
                        send_object_arg(panel, selector(c"setDirectoryURL:"), dir_url);
                    }
                    send_void(dir_ns, selector(c"release"));
                }
            }
        }

        let prompt = nsstring("Grant Access");
        if !prompt.is_null() {
            send_object_arg(panel, selector(c"setPrompt:"), prompt);
            send_void(prompt, selector(c"release"));
        }
        let text = nsstring(message);
        if !text.is_null() {
            send_object_arg(panel, selector(c"setMessage:"), text);
            send_void(text, selector(c"release"));
        }

        if send_isize(panel, selector(c"runModal")) != NS_MODAL_RESPONSE_OK {
            return None;
        }

        let url = send_object(panel, selector(c"URL"));
        if url.is_null() {
            return None;
        }

        // Keep the Powerbox extension active for the rest of the session. On a
        // non-sandboxed development build this simply returns NO.
        send_bool(url, selector(c"startAccessingSecurityScopedResource"));

        let path = send_object(url, selector(c"path"));
        let value = nsstring_to_string(path);
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    }
}

#[cfg(feature = "audio")]
pub(crate) fn pick_audio_files(
    multiple: bool,
    folders_only: bool,
    allowed_extensions: &[&str],
) -> Vec<String> {
    unsafe {
        let class = objc_getClass(c"NSOpenPanel".as_ptr());
        if class.is_null() {
            return Vec::new();
        }
        let panel = send_object(class, selector(c"openPanel"));
        if panel.is_null() {
            return Vec::new();
        }

        // Mixed file+folder picker (`folders_only == false`) enables BOTH files and
        // directories so single-clicking a folder and clicking Open imports it
        // recursively while double-clicking navigates inside.
        // Dedicated folder picker (`folders_only == true`) selects directories only.
        send_bool_arg(
            panel,
            selector(c"setCanChooseFiles:"),
            if folders_only { 0 } else { 1 },
        );
        send_bool_arg(panel, selector(c"setCanChooseDirectories:"), 1);
        send_bool_arg(
            panel,
            selector(c"setAllowsMultipleSelection:"),
            if multiple { 1 } else { 0 },
        );
        send_bool_arg(panel, selector(c"setCanCreateDirectories:"), 0);
        send_bool_arg(panel, selector(c"setResolvesAliases:"), 1);
        send_bool_arg(panel, selector(c"setShowsHiddenFiles:"), 0);

        let prompt = nsstring("Open");
        if !prompt.is_null() {
            send_object_arg(panel, selector(c"setPrompt:"), prompt);
            send_void(prompt, selector(c"release"));
        }
        let text = nsstring(if folders_only {
            "Choose music folders"
        } else {
            "Choose audio files or folders"
        });
        if !text.is_null() {
            send_object_arg(panel, selector(c"setMessage:"), text);
            send_void(text, selector(c"release"));
        }

        if !folders_only && !allowed_extensions.is_empty() {
            let arr_class = objc_getClass(c"NSMutableArray".as_ptr());
            if !arr_class.is_null() {
                let arr = send_object(
                    send_object(arr_class, selector(c"alloc")),
                    selector(c"init"),
                );
                if !arr.is_null() {
                    for ext in allowed_extensions {
                        let s = nsstring(ext);
                        if !s.is_null() {
                            send_object_arg(arr, selector(c"addObject:"), s);
                            send_void(s, selector(c"release"));
                        }
                    }
                    send_object_arg(panel, selector(c"setAllowedFileTypes:"), arr);
                    send_void(arr, selector(c"release"));
                }
            }
        }

        if send_isize(panel, selector(c"runModal")) != NS_MODAL_RESPONSE_OK {
            return Vec::new();
        }

        let urls = send_object(panel, selector(c"URLs"));
        if urls.is_null() {
            return Vec::new();
        }
        let count = send_usize(urls, selector(c"count"));
        let mut results = Vec::with_capacity(count);
        for idx in 0..count {
            let url = send_object_usize_arg(urls, selector(c"objectAtIndex:"), idx);
            if url.is_null() {
                continue;
            }
            send_bool(url, selector(c"startAccessingSecurityScopedResource"));
            let path = send_object(url, selector(c"path"));
            let value = nsstring_to_string(path);
            if !value.is_empty() {
                results.push(value);
            }
        }
        results
    }
}

unsafe fn nsstring(value: &str) -> Object {
    let class = objc_getClass(c"NSString".as_ptr());
    if class.is_null() {
        return ptr::null_mut();
    }
    let Ok(text) = CString::new(value) else {
        return ptr::null_mut();
    };
    let allocated = send_object(class, selector(c"alloc"));
    if allocated.is_null() {
        return ptr::null_mut();
    }
    send_object_arg(
        allocated,
        selector(c"initWithUTF8String:"),
        text.as_ptr() as Object,
    )
}

unsafe fn nsstring_to_string(value: Object) -> String {
    if value.is_null() {
        return String::new();
    }
    let utf8 = send_object(value, selector(c"UTF8String"));
    if utf8.is_null() {
        return String::new();
    }
    CStr::from_ptr(utf8 as *const c_char)
        .to_string_lossy()
        .into_owned()
}

unsafe fn selector(name: &CStr) -> Selector {
    sel_registerName(name.as_ptr())
}

unsafe fn send_object(receiver: Object, selector: Selector) -> Object {
    let function: unsafe extern "C" fn(Object, Selector) -> Object =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector)
}

unsafe fn send_object_arg(receiver: Object, selector: Selector, value: Object) -> Object {
    let function: unsafe extern "C" fn(Object, Selector, Object) -> Object =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector, value)
}

unsafe fn send_bool_arg(receiver: Object, selector: Selector, value: i8) {
    let function: unsafe extern "C" fn(Object, Selector, i8) =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector, value);
}

unsafe fn send_void(receiver: Object, selector: Selector) {
    let function: unsafe extern "C" fn(Object, Selector) =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector);
}

unsafe fn send_isize(receiver: Object, selector: Selector) -> isize {
    let function: unsafe extern "C" fn(Object, Selector) -> isize =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector)
}

unsafe fn send_bool(receiver: Object, selector: Selector) -> i8 {
    let function: unsafe extern "C" fn(Object, Selector) -> i8 =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector)
}

#[cfg(feature = "audio")]
unsafe fn send_usize(receiver: Object, selector: Selector) -> usize {
    let function: unsafe extern "C" fn(Object, Selector) -> usize =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector)
}

#[cfg(feature = "audio")]
unsafe fn send_object_usize_arg(receiver: Object, selector: Selector, value: usize) -> Object {
    let function: unsafe extern "C" fn(Object, Selector, usize) -> Object =
        mem::transmute(objc_msgSend as *const ());
    function(receiver, selector, value)
}

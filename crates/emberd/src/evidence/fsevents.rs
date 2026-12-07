//! A single file-level FSEvents stream for all configured history roots.
use super::history::Changes;
use fsevent_sys::{self as fs, core_foundation as cf};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::Arc;

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(queue: *mut c_void);
    fn FSEventStreamSetDispatchQueue(stream: fs::FSEventStreamRef, queue: *mut c_void);
}

// FSEvents owns one Arc reference for the lifetime of its callback context,
// including callbacks still finishing when the index worker drops the stream.
extern "C" fn retain(info: *const c_void) -> *const c_void {
    unsafe { Arc::increment_strong_count(info.cast::<Changes>()) };
    info
}
extern "C" fn release(info: *const c_void) {
    unsafe { Arc::decrement_strong_count(info.cast::<Changes>()) };
}

extern "C" fn receive(
    _: fs::FSEventStreamRef,
    info: *mut c_void,
    count: usize,
    raw_paths: *mut c_void,
    flags: *const u32,
    _: *const u64,
) {
    // FileEvents without UseCFTypes delivers count C strings and count flags.
    unsafe {
        let changes = &*info.cast::<Changes>();
        let paths = std::slice::from_raw_parts(raw_paths.cast::<*const c_char>(), count);
        let flags = std::slice::from_raw_parts(flags, count);
        for (&path, &flag) in paths.iter().zip(flags) {
            let lost = flag
                & (fs::kFSEventStreamEventFlagMustScanSubDirs
                    | fs::kFSEventStreamEventFlagUserDropped
                    | fs::kFSEventStreamEventFlagKernelDropped
                    | fs::kFSEventStreamEventFlagEventIdsWrapped
                    | fs::kFSEventStreamEventFlagRootChanged
                    | fs::kFSEventStreamEventFlagMount
                    | fs::kFSEventStreamEventFlagUnmount)
                != 0;
            let directory = flag & fs::kFSEventStreamEventFlagItemIsDir != 0;
            let path = Path::new(OsStr::from_bytes(CStr::from_ptr(path).to_bytes()));
            changes.record(path, directory, lost);
        }
    }
}

pub(super) struct Stream(fs::FSEventStreamRef);

impl Stream {
    pub fn flush(&self) {
        unsafe { fs::FSEventStreamFlushSync(self.0) }
    }

    pub fn start(roots: BTreeSet<&Path>, changes: Arc<Changes>) -> Option<Self> {
        if roots.is_empty() {
            return None;
        }
        unsafe {
            let paths = cf::CFArrayCreateMutable(ptr::null_mut(), 0, &cf::kCFTypeArrayCallBacks);
            if paths.is_null() {
                return None;
            }
            for root in roots {
                let path = CString::new(root.as_os_str().as_bytes()).ok();
                let string = path.map_or(ptr::null_mut(), |p| {
                    cf::CFStringCreateWithCString(
                        ptr::null_mut(),
                        p.as_ptr(),
                        cf::kCFStringEncodingUTF8,
                    )
                });
                if string.is_null() {
                    cf::CFRelease(paths);
                    return None;
                }
                cf::CFArrayAppendValue(paths, string);
                cf::CFRelease(string);
            }
            let context = fs::FSEventStreamContext {
                version: 0,
                info: Arc::as_ptr(&changes).cast_mut().cast(),
                retain: Some(retain),
                release: Some(release),
                copy_description: None,
            };
            let stream = fs::FSEventStreamCreate(
                ptr::null_mut(),
                receive,
                &context,
                paths,
                fs::kFSEventStreamEventIdSinceNow,
                0.1,
                fs::kFSEventStreamCreateFlagFileEvents | fs::kFSEventStreamCreateFlagWatchRoot,
            );
            cf::CFRelease(paths);
            if stream.is_null() {
                return None;
            }
            let queue = dispatch_queue_create(c"app.ember.history".as_ptr(), ptr::null());
            if queue.is_null() {
                fs::FSEventStreamRelease(stream);
                return None;
            }
            FSEventStreamSetDispatchQueue(stream, queue);
            dispatch_release(queue);
            if fs::FSEventStreamStart(stream) == 0 {
                fs::FSEventStreamInvalidate(stream);
                fs::FSEventStreamRelease(stream);
                return None;
            }
            Some(Self(stream))
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            fs::FSEventStreamStop(self.0);
            fs::FSEventStreamInvalidate(self.0);
            fs::FSEventStreamRelease(self.0);
        }
    }
}

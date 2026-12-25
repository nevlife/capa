use capa_core::{Error, ErrorKind};
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char};

/// C++ `capa::ErrorKind`, plus success.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum capa_status {
    CAPA_OK = 0,
    CAPA_INVALID_ARGUMENT = 1,
    CAPA_FAILED = 2,
    CAPA_SYSTEM = 3,
}

/// A view of bytes another side owns. `ptr` may be NULL when `len` is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_str {
    pub ptr: *const c_char,
    pub len: usize,
}

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
    static LAST_ERRNO: Cell<i32> = const { Cell::new(0) };
}

fn text_of(s: &str) -> CString {
    // A message may quote a name read from a file; a NUL in it would cut the C string short.
    CString::new(s.replace('\0', " ")).unwrap_or_default()
}

/// Sets this thread's last error and returns its status.
pub(crate) fn status_of(e: &Error) -> capa_status {
    let _ = LAST_ERROR.try_with(|l| *l.borrow_mut() = text_of(&e.what));
    let _ = LAST_ERRNO.try_with(|c| c.set(e.code));
    match e.kind {
        ErrorKind::InvalidArgument => capa_status::CAPA_INVALID_ARGUMENT,
        ErrorKind::Failed => capa_status::CAPA_FAILED,
        ErrorKind::System => capa_status::CAPA_SYSTEM,
    }
}

#[allow(dead_code)]
pub(crate) fn status(r: Result<(), Error>) -> capa_status {
    match r {
        Ok(()) => capa_status::CAPA_OK,
        Err(e) => status_of(&e),
    }
}

/// The message of the last call on this thread that did not return `CAPA_OK`.
#[unsafe(no_mangle)]
pub extern "C" fn capa_last_error() -> *const c_char {
    LAST_ERROR
        .try_with(|l| l.borrow().as_ptr())
        .unwrap_or(c"capa: no error text during thread exit".as_ptr())
}

/// The errno of that call's `CAPA_SYSTEM`, else 0.
#[unsafe(no_mangle)]
pub extern "C" fn capa_last_errno() -> i32 {
    LAST_ERRNO.try_with(Cell::get).unwrap_or(0)
}

/// A string a `capa_` function returned as `char *`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: a non-NULL `s` came from `owned()`, which leaked a CString, and is freed once.
        drop(unsafe { CString::from_raw(s) });
    }
}

pub(crate) fn owned(s: &str) -> *mut c_char {
    text_of(s).into_raw()
}

/// The bytes `s` views, as text. Not UTF-8 is replaced, as no name capa reads may hold it.
pub(crate) unsafe fn text(s: capa_str) -> String {
    if s.ptr.is_null() || s.len == 0 {
        return String::new();
    }
    // SAFETY: the caller passes `len` readable bytes at a non-NULL `ptr`.
    let bytes = unsafe { std::slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn view(s: &str) -> capa_str {
    capa_str {
        ptr: s.as_ptr().cast(),
        len: s.len(),
    }
}

/// `len` items at `ptr`, which may be NULL when `len` is 0.
pub(crate) unsafe fn items<'a, T>(ptr: *const T, len: usize) -> &'a [T] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the caller passes `len` valid items at a non-NULL `ptr`, alive for 'a.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

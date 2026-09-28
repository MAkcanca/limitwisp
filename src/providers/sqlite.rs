//! Reads one value from a SQLite key/value table using the system's SQLite library, loaded at runtime
//! (`winsqlite3.dll` ships with Windows, `libsqlite3` with macOS and Linux) — nothing is bundled.

use libloading::{Library, Symbol};
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

const LIBRARIES: &[&str] = if cfg!(windows) {
    &["winsqlite3.dll", "sqlite3.dll"]
} else if cfg!(target_os = "macos") {
    &["libsqlite3.dylib"]
} else {
    &["libsqlite3.so.0", "libsqlite3.so"]
};

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x1;

type Open = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Prepare = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int;
type BindText = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, c_int, isize) -> c_int;
type Step = unsafe extern "C" fn(*mut c_void) -> c_int;
type Column = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_void;
type ColumnBytes = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type Handle = unsafe extern "C" fn(*mut c_void) -> c_int;
type BusyTimeout = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

fn library() -> Option<&'static Library> {
    static LIB: OnceLock<Option<Library>> = OnceLock::new();
    LIB.get_or_init(|| LIBRARIES.iter().find_map(|name| unsafe { Library::new(*name) }.ok())).as_ref()
}

/// `SELECT value FROM ItemTable WHERE key = ?`, opened read-only.
pub fn read_item(db_path: &Path, key: &str) -> Option<String> {
    if !db_path.exists() {
        return None;
    }
    let lib = library()?;
    let path = CString::new(db_path.to_str()?).ok()?;
    let sql = CString::new("SELECT value FROM ItemTable WHERE key = ?1").ok()?;
    unsafe {
        let open: Symbol<Open> = lib.get(b"sqlite3_open_v2\0").ok()?;
        let busy: Symbol<BusyTimeout> = lib.get(b"sqlite3_busy_timeout\0").ok()?;
        let prepare: Symbol<Prepare> = lib.get(b"sqlite3_prepare_v2\0").ok()?;
        let bind: Symbol<BindText> = lib.get(b"sqlite3_bind_text\0").ok()?;
        let step: Symbol<Step> = lib.get(b"sqlite3_step\0").ok()?;
        let blob: Symbol<Column> = lib.get(b"sqlite3_column_blob\0").ok()?;
        let bytes: Symbol<ColumnBytes> = lib.get(b"sqlite3_column_bytes\0").ok()?;
        let finalize: Symbol<Handle> = lib.get(b"sqlite3_finalize\0").ok()?;
        let close: Symbol<Handle> = lib.get(b"sqlite3_close\0").ok()?;

        let mut db = std::ptr::null_mut();
        if open(path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) != SQLITE_OK {
            if !db.is_null() {
                close(db);
            }
            return None;
        }
        busy(db, 500);
        let mut stmt = std::ptr::null_mut();
        let mut result = None;
        if prepare(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) == SQLITE_OK {
            // -1 = SQLITE_TRANSIENT: SQLite copies the key.
            bind(stmt, 1, key.as_ptr().cast(), key.len() as c_int, -1);
            if step(stmt) == SQLITE_ROW {
                let (ptr, len) = (blob(stmt, 0), bytes(stmt, 0));
                if !ptr.is_null() && len > 0 {
                    let data = std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize);
                    result = String::from_utf8(data.to_vec()).ok();
                }
            }
            finalize(stmt);
        }
        close(db);
        result
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_database_is_none() {
        assert_eq!(super::read_item(std::path::Path::new("/definitely/not/here.vscdb"), "k"), None);
    }
}

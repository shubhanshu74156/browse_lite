//! Saved passwords in the desktop keyring (GNOME Keyring, KWallet...), through libsecret.
//! libsecret is loaded when first needed rather than linked: WebKitGTK depends on it, so
//! it is there wherever the browser runs, and if not, passwords are simply not offered.
//!
//! One keyring item per site (origin), holding that site's accounts as JSON. The calls
//! block (the keyring may ask to be unlocked), so they belong on a worker thread.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;

use gtk::glib::ffi as glib_ffi;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub username: String,
    pub password: String,
    /// When it was last saved or filled (Unix seconds), so the latest comes first.
    pub used: i64,
}

#[repr(C)]
struct SchemaAttribute {
    name: *const c_char,
    /// SECRET_SCHEMA_ATTRIBUTE_STRING is 0.
    kind: c_int,
}

/// `SecretSchema` from libsecret's secret-schema.h.
#[repr(C)]
struct Schema {
    name: *const c_char,
    flags: c_int,
    attributes: [SchemaAttribute; 32],
    reserved: c_int,
    reserved_pointers: [*mut c_void; 7],
}

type Error = *mut *mut glib_ffi::GError;
type Attributes = *mut glib_ffi::GHashTable;

type StoreFn = unsafe extern "C" fn(
    *const Schema,
    Attributes,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
    Error,
) -> c_int;
type LookupFn = unsafe extern "C" fn(*const Schema, Attributes, *mut c_void, Error) -> *mut c_char;
type ClearFn = unsafe extern "C" fn(*const Schema, Attributes, *mut c_void, Error) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut c_char);

struct Lib {
    schema: Schema,
    store: StoreFn,
    lookup: LookupFn,
    clear: ClearFn,
    free: FreeFn,
}

// SAFETY: the schema only points at static strings, and libsecret's synchronous calls may
// be made from any thread.
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

const ORIGIN: &CStr = c"origin";

fn lib() -> Option<&'static Lib> {
    static LIB: OnceLock<Option<Lib>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: dlopen/dlsym with NUL-terminated names; each symbol is cast to its
        // documented C signature. The library is never closed.
        unsafe {
            let handle = libc::dlopen(c"libsecret-1.so.0".as_ptr(), libc::RTLD_NOW);
            if handle.is_null() {
                return None;
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(handle, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            let mut attributes: [SchemaAttribute; 32] = std::array::from_fn(|_| SchemaAttribute {
                name: std::ptr::null(),
                kind: 0,
            });
            attributes[0] = SchemaAttribute {
                name: ORIGIN.as_ptr(),
                kind: 0,
            };
            Some(Lib {
                schema: Schema {
                    name: c"app.browse-lite.Password".as_ptr(),
                    flags: 0,
                    attributes,
                    reserved: 0,
                    reserved_pointers: [std::ptr::null_mut(); 7],
                },
                store: std::mem::transmute::<*mut c_void, StoreFn>(sym(
                    c"secret_password_storev_sync",
                )?),
                lookup: std::mem::transmute::<*mut c_void, LookupFn>(sym(
                    c"secret_password_lookupv_sync",
                )?),
                clear: std::mem::transmute::<*mut c_void, ClearFn>(sym(
                    c"secret_password_clearv_sync",
                )?),
                free: std::mem::transmute::<*mut c_void, FreeFn>(sym(c"secret_password_free")?),
            })
        }
    })
    .as_ref()
}

/// Whether the keyring library is there (the keyring itself may still refuse).
pub fn available() -> bool {
    lib().is_some()
}

/// A GHashTable of attributes, freed on drop; keeps its strings alive.
struct Table {
    table: Attributes,
    _strings: Vec<CString>,
}

impl Table {
    fn new(origin: Option<&str>) -> Result<Table, String> {
        // SAFETY: a new string-keyed table; it only borrows the keys and values, which
        // `_strings` keeps alive until it is unreferenced.
        unsafe {
            let table =
                glib_ffi::g_hash_table_new(Some(glib_ffi::g_str_hash), Some(glib_ffi::g_str_equal));
            let mut strings = Vec::new();
            if let Some(o) = origin {
                let value = CString::new(o).map_err(|_| "a NUL in the address")?;
                glib_ffi::g_hash_table_insert(
                    table,
                    ORIGIN.as_ptr() as *mut c_void,
                    value.as_ptr() as *mut c_void,
                );
                strings.push(value);
            }
            Ok(Table {
                table,
                _strings: strings,
            })
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        // SAFETY: the table made in `new`.
        unsafe { glib_ffi::g_hash_table_unref(self.table) };
    }
}

/// Turns a GError we own into its message.
unsafe fn take_error(error: *mut glib_ffi::GError) -> String {
    if error.is_null() {
        return "the keyring did not answer".into();
    }
    // SAFETY: a valid GError, freed here.
    unsafe {
        let message = CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned();
        glib_ffi::g_error_free(error);
        message
    }
}

/// The accounts saved for `origin`, latest first.
pub fn lookup(origin: &str) -> Result<Vec<Account>, String> {
    let lib = lib().ok_or("no keyring")?;
    let table = Table::new(Some(origin))?;
    let mut error = std::ptr::null_mut();
    // SAFETY: a valid schema and table; the returned string is ours to free.
    let secret =
        unsafe { (lib.lookup)(&lib.schema, table.table, std::ptr::null_mut(), &mut error) };
    if secret.is_null() {
        // No error: nothing saved.
        return if error.is_null() {
            Ok(Vec::new())
        } else {
            // SAFETY: set by the failed call.
            Err(unsafe { take_error(error) })
        };
    }
    // SAFETY: a NUL-terminated string from libsecret, wiped and freed after copying.
    let text = unsafe {
        let text = CStr::from_ptr(secret).to_string_lossy().into_owned();
        (lib.free)(secret);
        text
    };
    Ok(parse(&text))
}

/// Saves `accounts` as everything known for `origin` (none deletes the item).
pub fn store(origin: &str, host: &str, accounts: &[Account]) -> Result<(), String> {
    let lib = lib().ok_or("no keyring")?;
    if accounts.is_empty() {
        return clear(Some(origin));
    }
    let table = Table::new(Some(origin))?;
    let label = CString::new(format!("Browse Lite password for {host}"))
        .map_err(|_| "a NUL in the label")?;
    let secret = CString::new(serialize(accounts)).map_err(|_| "a NUL in the password")?;
    let mut error = std::ptr::null_mut();
    // SAFETY: valid schema, table and strings; NULL collection means the default one.
    let ok = unsafe {
        (lib.store)(
            &lib.schema,
            table.table,
            std::ptr::null(),
            label.as_ptr(),
            secret.as_ptr(),
            std::ptr::null_mut(),
            &mut error,
        )
    };
    if ok == 0 {
        // SAFETY: set by the failed call.
        return Err(unsafe { take_error(error) });
    }
    Ok(())
}

/// Deletes the passwords saved for `origin`, or all of the browser's.
pub fn clear(origin: Option<&str>) -> Result<(), String> {
    let lib = lib().ok_or("no keyring")?;
    let table = Table::new(origin)?;
    let mut error = std::ptr::null_mut();
    // SAFETY: valid schema and table. With no attributes, every item of the schema matches.
    unsafe { (lib.clear)(&lib.schema, table.table, std::ptr::null_mut(), &mut error) };
    if !error.is_null() {
        // SAFETY: set by the failed call.
        return Err(unsafe { take_error(error) });
    }
    Ok(())
}

fn serialize(accounts: &[Account]) -> String {
    let list: Vec<_> = accounts
        .iter()
        .map(|a| serde_json::json!({ "u": a.username, "p": a.password, "t": a.used }))
        .collect();
    serde_json::Value::from(list).to_string()
}

fn parse(text: &str) -> Vec<Account> {
    let mut accounts: Vec<Account> = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|a| {
            Some(Account {
                username: a["u"].as_str()?.to_string(),
                password: a["p"].as_str()?.to_string(),
                used: a["t"].as_i64().unwrap_or(0),
            })
        })
        .collect();
    accounts.sort_by_key(|a| std::cmp::Reverse(a.used));
    accounts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_round_trip_latest_first() {
        let a = |u: &str, t| Account {
            username: u.into(),
            password: format!("pw-{u}\"\\"),
            used: t,
        };
        let text = serialize(&[a("old", 1), a("new", 5)]);
        assert_eq!(parse(&text), vec![a("new", 5), a("old", 1)]);
        assert!(parse("not json").is_empty());
    }
}

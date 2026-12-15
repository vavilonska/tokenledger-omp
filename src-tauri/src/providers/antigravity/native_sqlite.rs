//! A read-only SQLite VFS for a single already-opened file. A file URI would
//! resolve the original path a second time; deserializing a database would copy
//! the entire conversation into memory. Neither is necessary for blob reads.
use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_void, CStr},
    fs::File,
    io::{ErrorKind, Read, Seek, SeekFrom},
    mem::size_of,
    ptr,
    sync::LazyLock,
};

use rusqlite::{config::DbConfig, ffi, limits::Limit, Connection, OpenFlags};

const VFS: &CStr = c"tokenledger-native-read";
const NAME: &CStr = c"metadata.db";

// xOpen is synchronous. Only the thread which supplied a handle can consume
// it, once. The process-wide registration is not the default VFS, holds no
// handles, and cannot open a path, a journal, a temporary file or an extension.
thread_local! {
    static PENDING: Cell<Option<(File, u64)>> = const { Cell::new(None) };
}

pub(super) fn open(file: &File, size: u64) -> Option<Connection> {
    static REGISTERED: LazyLock<bool> = LazyLock::new(register);
    if !*REGISTERED {
        return None;
    }
    PENDING.set(Some((file.try_clone().ok()?, size)));
    let result = Connection::open_with_flags_and_vfs(
        NAME.to_str().ok()?,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        VFS,
    );
    PENDING.take();
    let conn = result.ok()?;
    for (config, enabled) in [
        (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
        (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
        (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
        (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
    ] {
        if conn.set_db_config(config, enabled).ok()? != enabled {
            return None;
        }
    }
    for (limit, value) in [
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (Limit::SQLITE_LIMIT_COLUMN, 128),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 32),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 4),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 32 * 1024),
        (Limit::SQLITE_LIMIT_LENGTH, 16 * 1024 * 1024),
        (Limit::SQLITE_LIMIT_VDBE_OP, 8192),
        (Limit::SQLITE_LIMIT_WORKER_THREADS, 0),
    ] {
        conn.set_limit(limit, value).ok()?;
    }
    let mut ticks = 0;
    conn.progress_handler(
        1000,
        Some(move || {
            ticks += 1;
            ticks > 2000
        }),
    )
    .ok()?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-2048;")
        .ok()?;
    Some(conn)
}

fn register() -> bool {
    // SAFETY: zero initializes integers, nullable pointers and optional callbacks.
    // The version-1 VFS is registered once and must live for the entire process.
    let vfs = Box::new(ffi::sqlite3_vfs {
        iVersion: 1,
        szOsFile: size_of::<Handle>() as c_int,
        mxPathname: 128,
        zName: VFS.as_ptr(),
        xOpen: Some(acquire),
        xFullPathname: Some(full_name),
        xAccess: Some(access),
        xDelete: Some(deny_delete),
        xRandomness: Some(randomness),
        xSleep: Some(sleep),
        xCurrentTime: Some(current_time),
        ..unsafe { std::mem::zeroed() }
    });
    // SAFETY: SQLite takes a stable, writable pointer for its registry links.
    unsafe { ffi::sqlite3_vfs_register(Box::into_raw(vfs), 0) == ffi::SQLITE_OK }
}

#[repr(C)]
struct Handle {
    base: ffi::sqlite3_file,
    file: File,
    size: u64,
    remaining: u64,
}

static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xFileSize: Some(file_size),
    xDeviceCharacteristics: Some(characteristics),
    xFileControl: Some(control),
    xSectorSize: Some(sector_size),
    xLock: Some(lock),
    xUnlock: Some(lock),
    xCheckReservedLock: Some(reserved),
    xWrite: Some(deny_write),
    xTruncate: Some(deny_truncate),
    xSync: Some(deny_sync),
    // SAFETY: all remaining fields are optional callbacks for later versions.
    ..unsafe { std::mem::zeroed() }
};

// SAFETY for the callbacks below: SQLite supplies NUL-terminated names, writable
// outputs of the indicated sizes, and space for szOsFile bytes. It calls methods
// only between a successful xOpen and xClose, serially on this private connection.
unsafe extern "C" fn full_name(
    _: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    len: c_int,
    out: *mut c_char,
) -> c_int {
    let bytes = NAME.to_bytes_with_nul();
    if name.is_null() || CStr::from_ptr(name) != NAME || len < bytes.len() as c_int {
        return ffi::SQLITE_CANTOPEN;
    }
    ptr::copy_nonoverlapping(NAME.as_ptr(), out, bytes.len());
    ffi::SQLITE_OK
}

unsafe extern "C" fn acquire(
    _: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    raw: *mut ffi::sqlite3_file,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    (*raw).pMethods = ptr::null();
    if flags & ffi::SQLITE_OPEN_MAIN_DB == 0
        || flags & ffi::SQLITE_OPEN_READONLY == 0
        || name.is_null()
        || CStr::from_ptr(name) != NAME
    {
        return ffi::SQLITE_CANTOPEN;
    }
    let Ok(Some((file, size))) = PENDING.try_with(Cell::take) else {
        return ffi::SQLITE_CANTOPEN;
    };
    raw.cast::<Handle>().write(Handle {
        base: ffi::sqlite3_file { pMethods: &METHODS },
        file,
        size,
        remaining: 128 * 1024 * 1024,
    });
    if !out.is_null() {
        *out = ffi::SQLITE_OPEN_READONLY;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn close(raw: *mut ffi::sqlite3_file) -> c_int {
    ptr::drop_in_place(raw.cast::<Handle>());
    ffi::SQLITE_OK
}

unsafe extern "C" fn read(
    raw: *mut ffi::sqlite3_file,
    out: *mut c_void,
    amount: c_int,
    offset: i64,
) -> c_int {
    let handle = &mut *raw.cast::<Handle>();
    if !(1..=65536).contains(&amount) || offset < 0 || amount as u64 > handle.remaining {
        return ffi::SQLITE_IOERR_READ;
    }
    handle.remaining -= amount as u64;
    // xRead requires zero padding on a short read. Initialize before constructing
    // the Rust slice; an SQLite page buffer may be uninitialized.
    ptr::write_bytes(out.cast::<u8>(), 0, amount as usize);
    let available = handle.size.saturating_sub(offset as u64).min(amount as u64);
    let bytes = std::slice::from_raw_parts_mut(out.cast::<u8>(), available as usize);
    match handle
        .file
        .seek(SeekFrom::Start(offset as u64))
        .and_then(|_| handle.file.read_exact(bytes))
    {
        Ok(()) if available == amount as u64 => ffi::SQLITE_OK,
        Ok(()) => ffi::SQLITE_IOERR_SHORT_READ,
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => ffi::SQLITE_IOERR_SHORT_READ,
        Err(_) => ffi::SQLITE_IOERR_READ,
    }
}

unsafe extern "C" fn file_size(raw: *mut ffi::sqlite3_file, size: *mut i64) -> c_int {
    *size = (*raw.cast::<Handle>()).size as i64;
    ffi::SQLITE_OK
}
unsafe extern "C" fn characteristics(_: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_IMMUTABLE
}
unsafe extern "C" fn sector_size(_: *mut ffi::sqlite3_file) -> c_int {
    4096
}
unsafe extern "C" fn control(_: *mut ffi::sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    ffi::SQLITE_NOTFOUND
}
unsafe extern "C" fn lock(_: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    if level <= ffi::SQLITE_LOCK_SHARED {
        ffi::SQLITE_OK
    } else {
        ffi::SQLITE_READONLY
    }
}
unsafe extern "C" fn reserved(_: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    *out = 0;
    ffi::SQLITE_OK
}
unsafe extern "C" fn deny_write(
    _: *mut ffi::sqlite3_file,
    _: *const c_void,
    _: c_int,
    _: i64,
) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn deny_truncate(_: *mut ffi::sqlite3_file, _: i64) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn deny_sync(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn deny_delete(_: *mut ffi::sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    ffi::SQLITE_READONLY
}
unsafe extern "C" fn access(
    _: *mut ffi::sqlite3_vfs,
    _: *const c_char,
    _: c_int,
    out: *mut c_int,
) -> c_int {
    *out = 0;
    ffi::SQLITE_OK
}
unsafe extern "C" fn randomness(_: *mut ffi::sqlite3_vfs, count: c_int, out: *mut c_char) -> c_int {
    ffi::sqlite3_randomness(count, out.cast());
    count
}
unsafe extern "C" fn sleep(_: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    ffi::sqlite3_sleep(micros.saturating_add(999) / 1000).saturating_mul(1000)
}
unsafe extern "C" fn current_time(_: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    *out = 2440587.5 + chrono::Utc::now().timestamp_millis() as f64 / 86_400_000.0;
    ffi::SQLITE_OK
}

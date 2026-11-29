//! SQLite for a page whose threads share memory.
//!
//! The wasm SQLite (sqlite-wasm-rs) is built for one thread: its mutexes do
//! nothing and its default file system (`memvfs`) keeps files in `Rc`s and
//! `RefCell`s, with locks that never refuse anyone. Picacho's store reads and
//! writes from GPUI's Web Workers and from the page's thread at once, so two
//! of them would reach into the same file together ("RefCell already
//! borrowed"), or quietly read a page another was halfway through writing.
//!
//! [`init`] gives SQLite real mutexes and makes this module's file system
//! the default: files in memory, shared by every thread, with the locks a
//! disk's would have and the write-ahead log's shared memory, so readers go
//! on while the writer writes, as on the desktop.
//!
//! The page's own thread may not block (`Atomics.wait` throws there), so
//! every lock here spins; each is held only for a copy in memory.
// Every function here is a callback SQLite calls with its own pointers.
#![allow(unsafe_op_in_unsafe_fn)]
use sqlite_wasm_rs as ffi;
use sqlite_wasm_rs::vfs::{MemChunksFile, OsCallback, VfsFile};
use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// Before the first connection, on any thread.
pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // SQLite copies the table; it must come before initialization.
        let rc = ffi::sqlite3_config(ffi::SQLITE_CONFIG_MUTEX, &MUTEX_METHODS as *const ffi::sqlite3_mutex_methods);
        if rc != ffi::SQLITE_OK {
            super::log(&format!("SQLite's mutexes couldn't be set ({rc}): the database is not safe to share between threads"));
        }
        let rc = ffi::sqlite3_initialize();
        if rc != ffi::SQLITE_OK {
            super::log(&format!("SQLite couldn't start ({rc})"));
            return;
        }
        let vfs = Box::leak(Box::new(vfs()));
        let rc = ffi::sqlite3_vfs_register(vfs, 1);
        if rc != ffi::SQLITE_OK {
            super::log(&format!("SQLite's file system couldn't be registered ({rc})"));
        }
    });
}

// ---------------------------------------------------------------------------
// Locks that spin

struct Spin<T> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}
unsafe impl<T: Send> Sync for Spin<T> {}
unsafe impl<T: Send> Send for Spin<T> {}

impl<T> Spin<T> {
    const fn new(value: T) -> Self {
        Spin { held: AtomicBool::new(false), value: UnsafeCell::new(value) }
    }
    fn lock(&self) -> SpinGuard<'_, T> {
        while self
            .held
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.held.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        SpinGuard(self)
    }
}
struct SpinGuard<'a, T>(&'a Spin<T>);
impl<T> std::ops::Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0.value.get() }
    }
}
impl<T> std::ops::DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.0.value.get() }
    }
}
impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.0.held.store(false, Ordering::Release);
    }
}

/// A number for the calling thread, never 0.
fn thread_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local! {
        static ID: u32 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    ID.with(|id| *id)
}

// ---------------------------------------------------------------------------
// SQLite's mutexes (sqlite3_mutex_methods)

struct Mutex {
    /// The holding thread's `thread_id`, or 0.
    owner: AtomicU32,
    /// How many times the owner entered; only the owner touches it.
    depth: AtomicU32,
    recursive: bool,
}
impl Mutex {
    const fn new(recursive: bool) -> Self {
        Mutex { owner: AtomicU32::new(0), depth: AtomicU32::new(0), recursive }
    }
    fn try_enter(&self, me: u32) -> bool {
        if self.recursive && self.owner.load(Ordering::Relaxed) == me {
            self.depth.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        if self.owner.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            self.depth.store(1, Ordering::Relaxed);
            return true;
        }
        false
    }
}

// SQLITE_MUTEX_STATIC_MAIN (2) through SQLITE_MUTEX_STATIC_VFS3 (13).
const STATIC_FIRST: c_int = ffi::SQLITE_MUTEX_STATIC_MAIN;
const STATIC_COUNT: usize = 12;
static STATICS: [Mutex; STATIC_COUNT] = [const { Mutex::new(false) }; STATIC_COUNT];

fn is_static(m: *mut ffi::sqlite3_mutex) -> bool {
    let first = STATICS.as_ptr() as usize;
    let at = m as usize;
    at >= first && at < first + std::mem::size_of_val(&STATICS)
}

static MUTEX_METHODS: ffi::sqlite3_mutex_methods = ffi::sqlite3_mutex_methods {
    xMutexInit: Some(mutex_init),
    xMutexEnd: Some(mutex_init),
    xMutexAlloc: Some(mutex_alloc),
    xMutexFree: Some(mutex_free),
    xMutexEnter: Some(mutex_enter),
    xMutexTry: Some(mutex_try),
    xMutexLeave: Some(mutex_leave),
    xMutexHeld: Some(mutex_held),
    xMutexNotheld: Some(mutex_notheld),
};

unsafe extern "C" fn mutex_init() -> c_int {
    ffi::SQLITE_OK
}
unsafe extern "C" fn mutex_alloc(kind: c_int) -> *mut ffi::sqlite3_mutex {
    match kind {
        ffi::SQLITE_MUTEX_FAST => Box::into_raw(Box::new(Mutex::new(false))).cast(),
        ffi::SQLITE_MUTEX_RECURSIVE => Box::into_raw(Box::new(Mutex::new(true))).cast(),
        k if (STATIC_FIRST..STATIC_FIRST + STATIC_COUNT as c_int).contains(&k) => {
            (&STATICS[(k - STATIC_FIRST) as usize] as *const Mutex).cast_mut().cast()
        }
        _ => std::ptr::null_mut(),
    }
}
unsafe extern "C" fn mutex_free(m: *mut ffi::sqlite3_mutex) {
    if !m.is_null() && !is_static(m) {
        drop(Box::from_raw(m.cast::<Mutex>()));
    }
}
unsafe extern "C" fn mutex_enter(m: *mut ffi::sqlite3_mutex) {
    let m = &*m.cast::<Mutex>();
    let me = thread_id();
    while !m.try_enter(me) {
        while m.owner.load(Ordering::Relaxed) != 0 {
            std::hint::spin_loop();
        }
    }
}
unsafe extern "C" fn mutex_try(m: *mut ffi::sqlite3_mutex) -> c_int {
    if (*m.cast::<Mutex>()).try_enter(thread_id()) { ffi::SQLITE_OK } else { ffi::SQLITE_BUSY }
}
unsafe extern "C" fn mutex_leave(m: *mut ffi::sqlite3_mutex) {
    let m = &*m.cast::<Mutex>();
    if m.depth.fetch_sub(1, Ordering::Relaxed) == 1 {
        m.owner.store(0, Ordering::Release);
    }
}
unsafe extern "C" fn mutex_held(m: *mut ffi::sqlite3_mutex) -> c_int {
    (m.is_null() || (*m.cast::<Mutex>()).owner.load(Ordering::Relaxed) == thread_id()) as c_int
}
unsafe extern "C" fn mutex_notheld(m: *mut ffi::sqlite3_mutex) -> c_int {
    (m.is_null() || (*m.cast::<Mutex>()).owner.load(Ordering::Relaxed) != thread_id()) as c_int
}

// ---------------------------------------------------------------------------
// Files

/// A file's bytes and the locks every connection to it shares.
struct Node {
    data: Spin<MemChunksFile>,
    locks: Spin<Locks>,
    /// The write-ahead log's index, for a database file.
    shm: Spin<Shm>,
}
impl Node {
    fn new(data: MemChunksFile) -> Arc<Self> {
        Arc::new(Node { data: Spin::new(data), locks: Spin::new(Locks::default()), shm: Spin::new(Shm::default()) })
    }
}

/// What a disk's byte-range locks would say: how many hold SHARED, and
/// whether someone holds RESERVED, PENDING or EXCLUSIVE.
#[derive(Default)]
struct Locks {
    shared: u32,
    reserved: bool,
    pending: bool,
    exclusive: bool,
}

#[derive(Default)]
struct Shm {
    regions: Vec<Box<[u8]>>,
    /// Per lock slot: readers holding it, or -1 for a writer.
    slots: [i32; ffi::SQLITE_SHM_NLOCK as usize],
    /// Connections that mapped it.
    users: u32,
}

static FILES: Spin<BTreeMap<String, Arc<Node>>> = Spin::new(BTreeMap::new());

/// One connection's open file (SQLite allocates `szOsFile` bytes for it).
#[repr(C)]
struct File {
    base: ffi::sqlite3_file,
    handle: *mut Handle,
}
struct Handle {
    node: Arc<Node>,
    /// Named files are in `FILES`; temporary ones only here.
    name: Option<String>,
    delete_on_close: bool,
    /// SQLITE_LOCK_NONE .. SQLITE_LOCK_EXCLUSIVE.
    level: c_int,
    has_reserved: bool,
    has_pending: bool,
    shm_mapped: bool,
    shm_shared: u16,
    shm_exclusive: u16,
}

unsafe fn handle<'a>(file: *mut ffi::sqlite3_file) -> &'a mut Handle {
    &mut *(*file.cast::<File>()).handle
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: Some(x_shm_map),
    xShmLock: Some(x_shm_lock),
    xShmBarrier: Some(x_shm_barrier),
    xShmUnmap: Some(x_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

fn vfs() -> ffi::sqlite3_vfs {
    ffi::sqlite3_vfs {
        iVersion: 2,
        szOsFile: std::mem::size_of::<File>() as c_int,
        mxPathname: 1024,
        pNext: std::ptr::null_mut(),
        zName: c"picacho".as_ptr(),
        pAppData: std::ptr::null_mut(),
        xOpen: Some(x_open),
        xDelete: Some(x_delete),
        xAccess: Some(x_access),
        xFullPathname: Some(x_full_pathname),
        xDlOpen: None,
        xDlError: None,
        xDlSym: None,
        xDlClose: None,
        xRandomness: Some(x_randomness),
        xSleep: Some(x_sleep),
        xCurrentTime: Some(x_current_time),
        xGetLastError: Some(x_get_last_error),
        xCurrentTimeInt64: Some(x_current_time_int64),
        xSetSystemCall: None,
        xGetSystemCall: None,
        xNextSystemCall: None,
    }
}

unsafe extern "C" fn x_open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    (*file).pMethods = std::ptr::null();
    let main_db = flags & ffi::SQLITE_OPEN_MAIN_DB != 0;
    let fresh = || {
        Node::new(if main_db { MemChunksFile::waiting_for_write() } else { MemChunksFile::default() })
    };
    let (node, name) = if name.is_null() {
        (fresh(), None)
    } else {
        let Ok(name) = CStr::from_ptr(name).to_str() else {
            return ffi::SQLITE_CANTOPEN;
        };
        let mut files = FILES.lock();
        let node = match files.get(name) {
            Some(_) if flags & ffi::SQLITE_OPEN_EXCLUSIVE != 0 => return ffi::SQLITE_CANTOPEN,
            Some(node) => node.clone(),
            None if flags & ffi::SQLITE_OPEN_CREATE != 0 => {
                let node = fresh();
                files.insert(name.to_owned(), node.clone());
                node
            }
            None => return ffi::SQLITE_CANTOPEN,
        };
        (node, Some(name.to_owned()))
    };
    let handle = Box::new(Handle {
        node,
        name,
        delete_on_close: flags & ffi::SQLITE_OPEN_DELETEONCLOSE != 0,
        level: ffi::SQLITE_LOCK_NONE,
        has_reserved: false,
        has_pending: false,
        shm_mapped: false,
        shm_shared: 0,
        shm_exclusive: 0,
    });
    std::ptr::write(
        file.cast::<File>(),
        File { base: ffi::sqlite3_file { pMethods: &IO_METHODS }, handle: Box::into_raw(handle) },
    );
    if !out_flags.is_null() {
        *out_flags = flags;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    let f = &mut *file.cast::<File>();
    if f.handle.is_null() {
        return ffi::SQLITE_OK;
    }
    x_unlock(file, ffi::SQLITE_LOCK_NONE);
    x_shm_unmap(file, 0);
    let h = Box::from_raw(f.handle);
    f.handle = std::ptr::null_mut();
    if let (true, Some(name)) = (h.delete_on_close, &h.name) {
        let mut files = FILES.lock();
        // Not a file made since under the same name.
        if files.get(name).is_some_and(|n| Arc::ptr_eq(n, &h.node)) {
            files.remove(name);
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_read(file: *mut ffi::sqlite3_file, buf: *mut c_void, amount: c_int, offset: i64) -> c_int {
    let buf = std::slice::from_raw_parts_mut(buf.cast::<u8>(), amount as usize);
    match handle(file).node.data.lock().read(buf, offset as u64) {
        Ok(n) if n == buf.len() => ffi::SQLITE_OK,
        Ok(n) => {
            buf[n..].fill(0);
            ffi::SQLITE_IOERR_SHORT_READ
        }
        Err(e) => e.raw_code(),
    }
}

unsafe extern "C" fn x_write(file: *mut ffi::sqlite3_file, buf: *const c_void, amount: c_int, offset: i64) -> c_int {
    let buf = std::slice::from_raw_parts(buf.cast::<u8>(), amount as usize);
    match handle(file).node.data.lock().write(buf, offset as u64) {
        Ok(()) => ffi::SQLITE_OK,
        Err(e) => e.raw_code(),
    }
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: i64) -> c_int {
    let mut data = handle(file).node.data.lock();
    let current = data.size().unwrap_or(0);
    let size = size.max(0) as u64;
    let done = if size < current {
        data.truncate(size)
    } else if size > current {
        // Growing: what lies past the end already reads as zeros.
        data.write(&[0], size - 1)
    } else {
        Ok(())
    };
    match done {
        Ok(()) => ffi::SQLITE_OK,
        Err(e) => e.raw_code(),
    }
}

unsafe extern "C" fn x_sync(_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_file_size(file: *mut ffi::sqlite3_file, size: *mut i64) -> c_int {
    *size = handle(file).node.data.lock().size().unwrap_or(0) as i64;
    ffi::SQLITE_OK
}

/// As SQLite's own unix VFS does it, over one map in memory.
unsafe extern "C" fn x_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let h = handle(file);
    if h.level >= level {
        return ffi::SQLITE_OK;
    }
    let mut locks = h.node.locks.lock();
    match level {
        ffi::SQLITE_LOCK_SHARED => {
            if locks.pending || locks.exclusive {
                return ffi::SQLITE_BUSY;
            }
            locks.shared += 1;
            h.level = ffi::SQLITE_LOCK_SHARED;
        }
        ffi::SQLITE_LOCK_RESERVED => {
            if locks.reserved || locks.pending || locks.exclusive {
                return ffi::SQLITE_BUSY;
            }
            locks.reserved = true;
            h.has_reserved = true;
            h.level = ffi::SQLITE_LOCK_RESERVED;
        }
        ffi::SQLITE_LOCK_EXCLUSIVE => {
            // PENDING first: no new readers while the old ones finish.
            if !h.has_pending {
                if locks.pending || locks.exclusive {
                    return ffi::SQLITE_BUSY;
                }
                locks.pending = true;
                h.has_pending = true;
                h.level = ffi::SQLITE_LOCK_PENDING;
            }
            if locks.shared > 1 {
                return ffi::SQLITE_BUSY;
            }
            locks.exclusive = true;
            h.level = ffi::SQLITE_LOCK_EXCLUSIVE;
        }
        _ => return ffi::SQLITE_MISUSE,
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let h = handle(file);
    if h.level <= level {
        return ffi::SQLITE_OK;
    }
    let mut locks = h.node.locks.lock();
    if h.level == ffi::SQLITE_LOCK_EXCLUSIVE {
        locks.exclusive = false;
    }
    if h.has_pending {
        locks.pending = false;
        h.has_pending = false;
    }
    if h.has_reserved {
        locks.reserved = false;
        h.has_reserved = false;
    }
    if level == ffi::SQLITE_LOCK_NONE {
        locks.shared -= 1;
    }
    h.level = level;
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_check_reserved_lock(file: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    let locks = handle(file).node.locks.lock();
    *out = (locks.reserved || locks.pending || locks.exclusive) as c_int;
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_file_control(_file: *mut ffi::sqlite3_file, _op: c_int, _arg: *mut c_void) -> c_int {
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn x_sector_size(_file: *mut ffi::sqlite3_file) -> c_int {
    512
}

unsafe extern "C" fn x_device_characteristics(_file: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_POWERSAFE_OVERWRITE
}

unsafe extern "C" fn x_shm_map(
    file: *mut ffi::sqlite3_file,
    region: c_int,
    size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    let h = handle(file);
    let mut shm = h.node.shm.lock();
    if !h.shm_mapped {
        h.shm_mapped = true;
        shm.users += 1;
    }
    let region = region as usize;
    if shm.regions.len() <= region {
        if extend == 0 {
            *out = std::ptr::null_mut();
            return ffi::SQLITE_OK;
        }
        while shm.regions.len() <= region {
            shm.regions.push(vec![0u8; size as usize].into_boxed_slice());
        }
    }
    // A region's bytes never move: each is its own allocation.
    *out = shm.regions[region].as_mut_ptr().cast();
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_shm_lock(file: *mut ffi::sqlite3_file, offset: c_int, n: c_int, flags: c_int) -> c_int {
    let h = handle(file);
    let mut shm = h.node.shm.lock();
    let range = offset as usize..(offset + n) as usize;
    let mask: u16 = ((1u16 << n) - 1) << offset;
    if flags & ffi::SQLITE_SHM_UNLOCK != 0 {
        for i in range {
            let bit = 1u16 << i;
            if h.shm_shared & bit != 0 {
                shm.slots[i] -= 1;
            } else if h.shm_exclusive & bit != 0 {
                shm.slots[i] = 0;
            }
        }
        h.shm_shared &= !mask;
        h.shm_exclusive &= !mask;
    } else if flags & ffi::SQLITE_SHM_SHARED != 0 {
        if h.shm_shared & mask == mask {
            return ffi::SQLITE_OK;
        }
        if range.clone().any(|i| shm.slots[i] < 0) {
            return ffi::SQLITE_BUSY;
        }
        for i in range {
            shm.slots[i] += 1;
        }
        h.shm_shared |= mask;
    } else {
        if h.shm_exclusive & mask == mask {
            return ffi::SQLITE_OK;
        }
        if range.clone().any(|i| shm.slots[i] != 0 && h.shm_exclusive & (1 << i) == 0) {
            return ffi::SQLITE_BUSY;
        }
        for i in range {
            shm.slots[i] = -1;
        }
        h.shm_exclusive |= mask;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_shm_barrier(file: *mut ffi::sqlite3_file) {
    std::sync::atomic::fence(Ordering::SeqCst);
    drop(handle(file).node.shm.lock());
}

unsafe extern "C" fn x_shm_unmap(file: *mut ffi::sqlite3_file, delete: c_int) -> c_int {
    let h = handle(file);
    if !h.shm_mapped {
        return ffi::SQLITE_OK;
    }
    x_shm_lock(file, 0, ffi::SQLITE_SHM_NLOCK, ffi::SQLITE_SHM_UNLOCK);
    let mut shm = h.node.shm.lock();
    h.shm_mapped = false;
    shm.users -= 1;
    if shm.users == 0 && delete != 0 {
        shm.regions.clear();
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_delete(_vfs: *mut ffi::sqlite3_vfs, name: *const c_char, _sync_dir: c_int) -> c_int {
    let Ok(name) = CStr::from_ptr(name).to_str() else {
        return ffi::SQLITE_IOERR_DELETE;
    };
    match FILES.lock().remove(name) {
        Some(_) => ffi::SQLITE_OK,
        None => ffi::SQLITE_IOERR_DELETE_NOENT,
    }
}

unsafe extern "C" fn x_access(_vfs: *mut ffi::sqlite3_vfs, name: *const c_char, _flags: c_int, out: *mut c_int) -> c_int {
    *out = CStr::from_ptr(name).to_str().is_ok_and(|n| FILES.lock().contains_key(n)) as c_int;
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_full_pathname(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    capacity: c_int,
    out: *mut c_char,
) -> c_int {
    let bytes = CStr::from_ptr(name).to_bytes_with_nul();
    if bytes.len() > capacity as usize {
        return ffi::SQLITE_CANTOPEN;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out, bytes.len());
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_randomness(_vfs: *mut ffi::sqlite3_vfs, n: c_int, out: *mut c_char) -> c_int {
    let buf = std::slice::from_raw_parts_mut(out.cast::<u8>(), n as usize);
    ffi::WasmOsCallback.random(buf) as c_int
}

/// A worker waits; the page's thread, which may not, spins out the rest.
unsafe extern "C" fn x_sleep(_vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    let until = js_sys::Date::now() + micros as f64 / 1000.0;
    ffi::WasmOsCallback.sleep(std::time::Duration::from_micros(micros as u64));
    while js_sys::Date::now() < until {
        std::hint::spin_loop();
    }
    micros
}

/// Milliseconds since the Julian epoch, as SQLite counts them.
fn julian_ms() -> i64 {
    ffi::WasmOsCallback.epoch_timestamp_in_ms().unwrap_or(0) + 210_866_760_000_000
}

unsafe extern "C" fn x_current_time(_vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    *out = julian_ms() as f64 / 86_400_000.0;
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_current_time_int64(_vfs: *mut ffi::sqlite3_vfs, out: *mut i64) -> c_int {
    *out = julian_ms();
    ffi::SQLITE_OK
}

unsafe extern "C" fn x_get_last_error(_vfs: *mut ffi::sqlite3_vfs, _n: c_int, _out: *mut c_char) -> c_int {
    0
}


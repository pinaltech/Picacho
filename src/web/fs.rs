//! Files in the browser: std's `fs` interface over memory, for the visit.
//!
//! Picacho keeps a few things beside its database (drafts' attachments,
//! downloaded parts, pictures, rendered logos). A web page has no file
//! system of its own, so those live here, in a map shared by every thread,
//! and are gone when the page closes: the mail itself is on the server and
//! comes back on the next visit. (`Path::exists` and friends go to std,
//! which has no files here, and answer false; code that must find what it
//! wrote reads it back with `metadata`.)
#![allow(dead_code)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use web_time::SystemTime;

#[derive(Clone)]
enum Node {
    File(Arc<Mutex<Data>>),
    Dir(SystemTime),
}
struct Data {
    bytes: Vec<u8>,
    modified: SystemTime,
}

fn tree() -> MutexGuard<'static, BTreeMap<PathBuf, Node>> {
    static TREE: OnceLock<Mutex<BTreeMap<PathBuf, Node>>> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("/"), Node::Dir(SystemTime::now()));
        Mutex::new(map)
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// `path` made absolute, without `.` and `..`.
fn norm(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in path.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}
fn not_found(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{}: no such file", path.display()))
}
fn parent_is_dir(map: &BTreeMap<PathBuf, Node>, path: &Path) -> io::Result<()> {
    match path.parent() {
        None => Ok(()),
        Some(p) => match map.get(p) {
            Some(Node::Dir(_)) => Ok(()),
            _ => Err(not_found(p)),
        },
    }
}

// ── Whole files ─────────────────────────────────────────────────────────────

pub fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    let path = norm(path.as_ref());
    match tree().get(&path) {
        Some(Node::File(d)) => Ok(d.lock().unwrap().bytes.clone()),
        Some(Node::Dir(_)) => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
        None => Err(not_found(&path)),
    }
}
pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
pub fn write<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    parent_is_dir(&map, &path)?;
    match map.get(&path) {
        Some(Node::Dir(_)) => return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
        Some(Node::File(d)) => {
            let mut d = d.lock().unwrap();
            d.bytes = contents.as_ref().to_vec();
            d.modified = SystemTime::now();
        }
        None => {
            map.insert(
                path,
                Node::File(Arc::new(Mutex::new(Data { bytes: contents.as_ref().to_vec(), modified: SystemTime::now() }))),
            );
        }
    }
    Ok(())
}
pub fn exists<P: AsRef<Path>>(path: P) -> io::Result<bool> {
    Ok(tree().contains_key(&norm(path.as_ref())))
}
pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<u64> {
    let bytes = read(from)?;
    let n = bytes.len() as u64;
    write(to, bytes)?;
    Ok(n)
}
pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    let (from, to) = (norm(from.as_ref()), norm(to.as_ref()));
    let mut map = tree();
    if !map.contains_key(&from) {
        return Err(not_found(&from));
    }
    parent_is_dir(&map, &to)?;
    let moved: Vec<PathBuf> = map.keys().filter(|k| k.starts_with(&from)).cloned().collect();
    for old in moved {
        let node = map.remove(&old).unwrap();
        let rest = old.strip_prefix(&from).unwrap().to_owned();
        let new = if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
        map.insert(new, node);
    }
    Ok(())
}
pub fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    match map.get(&path) {
        Some(Node::File(_)) => {
            map.remove(&path);
            Ok(())
        }
        Some(Node::Dir(_)) => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
        None => Err(not_found(&path)),
    }
}

// ── Folders ─────────────────────────────────────────────────────────────────

pub fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    let mut at = PathBuf::from("/");
    for c in path.components().skip(1) {
        at.push(c);
        match map.get(&at) {
            Some(Node::Dir(_)) => {}
            Some(Node::File(_)) => return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory")),
            None => {
                map.insert(at.clone(), Node::Dir(SystemTime::now()));
            }
        }
    }
    Ok(())
}
pub fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    if map.contains_key(&path) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "already exists"));
    }
    parent_is_dir(&map, &path)?;
    map.insert(path, Node::Dir(SystemTime::now()));
    Ok(())
}
pub fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    if map.keys().any(|k| k != &path && k.starts_with(&path)) {
        return Err(io::Error::new(io::ErrorKind::DirectoryNotEmpty, "not empty"));
    }
    map.remove(&path).map(|_| ()).ok_or_else(|| not_found(&path))
}
pub fn remove_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = norm(path.as_ref());
    let mut map = tree();
    if !map.contains_key(&path) {
        return Err(not_found(&path));
    }
    map.retain(|k, _| !k.starts_with(&path));
    Ok(())
}
pub fn canonicalize<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    let path = norm(path.as_ref());
    if tree().contains_key(&path) { Ok(path) } else { Err(not_found(&path)) }
}

pub struct DirBuilder {
    recursive: bool,
}
impl Default for DirBuilder {
    fn default() -> Self {
        Self::new()
    }
}
impl DirBuilder {
    pub fn new() -> Self {
        Self { recursive: false }
    }
    pub fn recursive(&mut self, recursive: bool) -> &mut Self {
        self.recursive = recursive;
        self
    }
    pub fn create<P: AsRef<Path>>(&self, path: P) -> io::Result<()> {
        if self.recursive { create_dir_all(path) } else { create_dir(path) }
    }
}

// ── Metadata ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileType {
    dir: bool,
}
impl FileType {
    pub fn is_dir(&self) -> bool {
        self.dir
    }
    pub fn is_file(&self) -> bool {
        !self.dir
    }
    pub fn is_symlink(&self) -> bool {
        false
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permissions {
    readonly: bool,
}
impl Permissions {
    pub fn readonly(&self) -> bool {
        self.readonly
    }
    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }
}
#[derive(Clone, Debug)]
pub struct Metadata {
    dir: bool,
    len: u64,
    modified: SystemTime,
}
impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.dir
    }
    pub fn is_file(&self) -> bool {
        !self.dir
    }
    pub fn is_symlink(&self) -> bool {
        false
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn file_type(&self) -> FileType {
        FileType { dir: self.dir }
    }
    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
    pub fn accessed(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
    pub fn created(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
    pub fn permissions(&self) -> Permissions {
        Permissions { readonly: false }
    }
}
fn meta(node: &Node) -> Metadata {
    match node {
        Node::Dir(t) => Metadata { dir: true, len: 0, modified: *t },
        Node::File(d) => {
            let d = d.lock().unwrap();
            Metadata { dir: false, len: d.bytes.len() as u64, modified: d.modified }
        }
    }
}
pub fn metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    let path = norm(path.as_ref());
    tree().get(&path).map(meta).ok_or_else(|| not_found(&path))
}
pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    metadata(path)
}
pub fn set_permissions<P: AsRef<Path>>(_path: P, _perm: Permissions) -> io::Result<()> {
    Ok(())
}

pub struct DirEntry {
    path: PathBuf,
    meta: Metadata,
}
impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }
    pub fn file_name(&self) -> OsString {
        self.path.file_name().map(|n| n.to_owned()).unwrap_or_default()
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        Ok(self.meta.clone())
    }
    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(self.meta.file_type())
    }
}
pub struct ReadDir(std::vec::IntoIter<DirEntry>);
impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(Ok)
    }
}
pub fn read_dir<P: AsRef<Path>>(path: P) -> io::Result<ReadDir> {
    let path = norm(path.as_ref());
    let map = tree();
    match map.get(&path) {
        Some(Node::Dir(_)) => {}
        Some(Node::File(_)) => return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory")),
        None => return Err(not_found(&path)),
    }
    // Shown with the path as given (relative stays relative), as std does.
    let given = path.clone();
    let entries: Vec<DirEntry> = map
        .iter()
        .filter(|(k, _)| k.parent() == Some(given.as_path()))
        .map(|(k, n)| DirEntry { path: k.clone(), meta: meta(n) })
        .collect();
    Ok(ReadDir(entries.into_iter()))
}

// ── Open files ──────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}
impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn read(&mut self, v: bool) -> &mut Self {
        self.read = v;
        self
    }
    pub fn write(&mut self, v: bool) -> &mut Self {
        self.write = v;
        self
    }
    pub fn append(&mut self, v: bool) -> &mut Self {
        self.append = v;
        self
    }
    pub fn truncate(&mut self, v: bool) -> &mut Self {
        self.truncate = v;
        self
    }
    pub fn create(&mut self, v: bool) -> &mut Self {
        self.create = v;
        self
    }
    pub fn create_new(&mut self, v: bool) -> &mut Self {
        self.create_new = v;
        self
    }
    pub fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        let path = norm(path.as_ref());
        let mut map = tree();
        let data = match map.get(&path) {
            Some(Node::Dir(_)) => return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
            Some(Node::File(_)) if self.create_new => {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "already exists"));
            }
            Some(Node::File(d)) => d.clone(),
            None if self.create || self.create_new => {
                parent_is_dir(&map, &path)?;
                let d = Arc::new(Mutex::new(Data { bytes: Vec::new(), modified: SystemTime::now() }));
                map.insert(path.clone(), Node::File(d.clone()));
                d
            }
            None => return Err(not_found(&path)),
        };
        if self.truncate && (self.write || self.append) {
            data.lock().unwrap().bytes.clear();
        }
        let at = if self.append { data.lock().unwrap().bytes.len() as u64 } else { 0 };
        Ok(File { data, at: Mutex::new(at), append: self.append })
    }
}

/// An open file: its contents (shared with the map) and this handle's position.
pub struct File {
    data: Arc<Mutex<Data>>,
    at: Mutex<u64>,
    append: bool,
}
#[derive(Debug)]
pub enum TryLockError {
    Error(io::Error),
    WouldBlock,
}
impl File {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().read(true).open(path)
    }
    pub fn create<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().write(true).create(true).truncate(true).open(path)
    }
    pub fn create_new<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(path)
    }
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        let d = self.data.lock().unwrap();
        Ok(Metadata { dir: false, len: d.bytes.len() as u64, modified: d.modified })
    }
    pub fn set_len(&self, size: u64) -> io::Result<()> {
        self.data.lock().unwrap().bytes.resize(size as usize, 0);
        Ok(())
    }
    pub fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn try_clone(&self) -> io::Result<File> {
        Ok(File { data: self.data.clone(), at: Mutex::new(*self.at.lock().unwrap()), append: self.append })
    }
    pub fn set_permissions(&self, _perm: Permissions) -> io::Result<()> {
        Ok(())
    }
    pub fn set_modified(&self, time: SystemTime) -> io::Result<()> {
        self.data.lock().unwrap().modified = time;
        Ok(())
    }
    /// One page, one process: locks always succeed.
    pub fn lock(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn lock_shared(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn try_lock(&self) -> Result<(), TryLockError> {
        Ok(())
    }
    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        Ok(())
    }
    pub fn unlock(&self) -> io::Result<()> {
        Ok(())
    }
    fn read_at(&self, buf: &mut [u8]) -> io::Result<usize> {
        let d = self.data.lock().unwrap();
        let mut at = self.at.lock().unwrap();
        let start = (*at as usize).min(d.bytes.len());
        let n = buf.len().min(d.bytes.len() - start);
        buf[..n].copy_from_slice(&d.bytes[start..start + n]);
        *at += n as u64;
        Ok(n)
    }
    fn write_at(&self, buf: &[u8]) -> io::Result<usize> {
        let mut d = self.data.lock().unwrap();
        let mut at = self.at.lock().unwrap();
        if self.append {
            *at = d.bytes.len() as u64;
        }
        let start = *at as usize;
        if d.bytes.len() < start + buf.len() {
            d.bytes.resize(start + buf.len(), 0);
        }
        d.bytes[start..start + buf.len()].copy_from_slice(buf);
        d.modified = SystemTime::now();
        *at += buf.len() as u64;
        Ok(buf.len())
    }
    fn seek_to(&self, pos: SeekFrom) -> io::Result<u64> {
        let len = self.data.lock().unwrap().bytes.len() as i64;
        let mut at = self.at.lock().unwrap();
        let new = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(d) => len + d,
            SeekFrom::Current(d) => *at as i64 + d,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        *at = new as u64;
        Ok(*at)
    }
}
impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_at(buf)
    }
}
impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_at(buf)
    }
}
impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_at(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_at(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.seek_to(pos)
    }
}
impl Seek for &File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.seek_to(pos)
    }
}
impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("File")
    }
}

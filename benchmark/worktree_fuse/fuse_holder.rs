//! Historical baseline unprivileged `rfuse3 0.0.8` copy-up overlayfs mount holder for the
//! #1069 (BAT-03) A/B/C benchmark.
//!
//! Retained for reproducibility against the original #1069 measurement after production
//! `worktree-fuse` moved to `libfuse-fs 0.3.0` / `asyncfuse 0.1.14`. Originally matched
//! Libra's `worktree-fuse` transport and protocol capabilities (`max_write = 128 KiB`,
//! `FUSE_WRITEBACK_CACHE` off, `FUSE_FLOCK_LOCKS` off, `FUSE_PASSTHROUGH` absent,
//! `fsname = "libra-worktree-fuse"`), while avoiding `libfuse-fs 0.1.13`'s Linux
//! `open_by_handle_at(2)` `CAP_DAC_READ_SEARCH` (`EPERM`) bug so unprivileged Linux hosts
//! can execute the live N=8 A/B/C benchmark honestly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink as unix_symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::stream;
use rfuse3::path::reply::{
    DirectoryEntry, DirectoryEntryPlus, FileAttr, ReplyAttr, ReplyCreated, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEntry, ReplyInit, ReplyOpen, ReplyStatFs, ReplyWrite,
};
use rfuse3::path::{PathFilesystem, Request, Session};
use rfuse3::{FileType, MountOptions, Result as FuseResult, SetAttr};

const TTL: Duration = Duration::ZERO;

struct CopyUpOverlayFs {
    lower: PathBuf,
    upper: PathBuf,
    whiteouts: RwLock<HashSet<PathBuf>>,
    open_files: Mutex<HashMap<u64, Arc<File>>>,
    next_fh: AtomicU64,
}

impl CopyUpOverlayFs {
    fn new(lower: PathBuf, upper: PathBuf) -> Self {
        Self {
            lower,
            upper,
            whiteouts: RwLock::new(HashSet::new()),
            open_files: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
        }
    }

    fn rel_path(os: &OsStr) -> PathBuf {
        let p = Path::new(os);
        let mut out = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(seg) => out.push(seg),
                Component::ParentDir => {
                    out.pop();
                }
                Component::Prefix(_) => {}
            }
        }
        out
    }

    fn join_child(parent: &OsStr, name: &OsStr) -> PathBuf {
        let mut rel = Self::rel_path(parent);
        rel.push(name);
        rel
    }

    fn is_whited_out(&self, rel: &Path) -> bool {
        let guard = match self.whiteouts.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut cur = PathBuf::new();
        for comp in rel.components() {
            if let Component::Normal(seg) = comp {
                cur.push(seg);
                if guard.contains(&cur) {
                    return true;
                }
            }
        }
        false
    }

    fn clear_whiteout(&self, rel: &Path) {
        let mut guard = match self.whiteouts.write() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.remove(rel);
    }

    fn mark_whiteout(&self, rel: &Path) {
        let mut guard = match self.whiteouts.write() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.insert(rel.to_path_buf());
    }

    fn resolve_existing(&self, rel: &Path) -> Option<PathBuf> {
        if rel.as_os_str().is_empty() {
            return Some(self.upper.clone());
        }
        let up = self.upper.join(rel);
        if fs::symlink_metadata(&up).is_ok() {
            return Some(up);
        }
        if self.is_whited_out(rel) {
            return None;
        }
        let lo = self.lower.join(rel);
        if fs::symlink_metadata(&lo).is_ok() {
            return Some(lo);
        }
        None
    }

    fn ensure_upper_parent(&self, rel: &Path) -> io::Result<()> {
        if let Some(parent) = rel.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(self.upper.join(parent))?;
        }
        Ok(())
    }

    fn copy_up(&self, rel: &Path) -> io::Result<PathBuf> {
        let up = self.upper.join(rel);
        if fs::symlink_metadata(&up).is_ok() {
            return Ok(up);
        }
        if self.is_whited_out(rel) {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        let lo = self.lower.join(rel);
        let meta = fs::symlink_metadata(&lo)?;
        self.ensure_upper_parent(rel)?;
        let ft = meta.file_type();
        if ft.is_dir() {
            fs::create_dir_all(&up)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&lo)?;
            unix_symlink(&target, &up)?;
        } else {
            fs::copy(&lo, &up)?;
            fs::set_permissions(&up, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        }
        self.clear_whiteout(rel);
        Ok(up)
    }

    fn meta_to_attr(meta: &fs::Metadata) -> FileAttr {
        let mode = meta.mode();
        let kind = match mode & libc::S_IFMT {
            libc::S_IFDIR => FileType::Directory,
            libc::S_IFREG => FileType::RegularFile,
            libc::S_IFLNK => FileType::Symlink,
            libc::S_IFCHR => FileType::CharDevice,
            libc::S_IFBLK => FileType::BlockDevice,
            libc::S_IFIFO => FileType::NamedPipe,
            libc::S_IFSOCK => FileType::Socket,
            _ => FileType::RegularFile,
        };
        let to_sys = |sec: i64, nsec: i64| -> SystemTime {
            if sec >= 0 {
                UNIX_EPOCH + Duration::new(sec as u64, nsec.max(0) as u32)
            } else {
                UNIX_EPOCH
            }
        };
        FileAttr {
            size: meta.size(),
            blocks: meta.blocks(),
            atime: to_sys(meta.atime(), meta.atime_nsec()),
            mtime: to_sys(meta.mtime(), meta.mtime_nsec()),
            ctime: to_sys(meta.ctime(), meta.ctime_nsec()),
            kind,
            perm: (mode & 0o7777) as u16,
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: meta.rdev() as u32,
            blksize: meta.blksize() as u32,
        }
    }

    fn io_err(err: io::Error) -> rfuse3::Errno {
        rfuse3::Errno::from(err.raw_os_error().unwrap_or(libc::EIO))
    }

    fn alloc_fh(&self, file: File) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let mut map = match self.open_files.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        map.insert(fh, Arc::new(file));
        fh
    }

    fn get_fh(&self, fh: u64) -> Option<Arc<File>> {
        let map = match self.open_files.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        map.get(&fh).cloned()
    }

    fn merged_dir_entries(&self, rel: &Path) -> io::Result<Vec<(OsString, FileAttr)>> {
        let mut merged: BTreeMap<OsString, FileAttr> = BTreeMap::new();
        let lo_dir = if rel.as_os_str().is_empty() {
            self.lower.clone()
        } else {
            self.lower.join(rel)
        };
        if !self.is_whited_out(rel) && lo_dir.is_dir() {
            for entry in fs::read_dir(&lo_dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let child_rel = rel.join(&name);
                if self.is_whited_out(&child_rel) {
                    continue;
                }
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    merged.insert(name, Self::meta_to_attr(&meta));
                }
            }
        }
        let up_dir = if rel.as_os_str().is_empty() {
            self.upper.clone()
        } else {
            self.upper.join(rel)
        };
        if up_dir.is_dir() {
            for entry in fs::read_dir(&up_dir)? {
                let entry = entry?;
                let name = entry.file_name();
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    merged.insert(name, Self::meta_to_attr(&meta));
                }
            }
        }
        Ok(merged.into_iter().collect())
    }
}

impl PathFilesystem for CopyUpOverlayFs {
    async fn init(&self, _req: Request) -> FuseResult<ReplyInit> {
        Ok(ReplyInit {
            max_write: NonZeroU32::new(128 * 1024).unwrap_or(NonZeroU32::MIN),
        })
    }

    async fn destroy(&self, _req: Request) {}

    async fn lookup(&self, _req: Request, parent: &OsStr, name: &OsStr) -> FuseResult<ReplyEntry> {
        let rel = Self::join_child(parent, name);
        let real = self
            .resolve_existing(&rel)
            .ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?;
        let meta = fs::symlink_metadata(&real).map_err(Self::io_err)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn getattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        fh: Option<u64>,
        _flags: u32,
    ) -> FuseResult<ReplyAttr> {
        if let Some(fh_id) = fh
            && let Some(file) = self.get_fh(fh_id)
        {
            let meta = file.metadata().map_err(Self::io_err)?;
            return Ok(ReplyAttr {
                ttl: TTL,
                attr: Self::meta_to_attr(&meta),
            });
        }
        let rel = Self::rel_path(path.ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?);
        let real = self
            .resolve_existing(&rel)
            .ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?;
        let meta = fs::symlink_metadata(&real).map_err(Self::io_err)?;
        Ok(ReplyAttr {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn setattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        fh: Option<u64>,
        set_attr: SetAttr,
    ) -> FuseResult<ReplyAttr> {
        if let Some(fh_id) = fh
            && let Some(file) = self.get_fh(fh_id)
        {
            if let Some(size) = set_attr.size {
                file.set_len(size).map_err(Self::io_err)?;
            }
            if let Some(mode) = set_attr.mode {
                file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))
                    .map_err(Self::io_err)?;
            }
            let meta = file.metadata().map_err(Self::io_err)?;
            return Ok(ReplyAttr {
                ttl: TTL,
                attr: Self::meta_to_attr(&meta),
            });
        }
        let rel = Self::rel_path(path.ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?);
        let up = self.copy_up(&rel).map_err(Self::io_err)?;
        if let Some(size) = set_attr.size {
            let f = OpenOptions::new().write(true).open(&up).map_err(Self::io_err)?;
            f.set_len(size).map_err(Self::io_err)?;
        }
        if let Some(mode) = set_attr.mode {
            fs::set_permissions(&up, fs::Permissions::from_mode(mode & 0o7777))
                .map_err(Self::io_err)?;
        }
        let meta = fs::symlink_metadata(&up).map_err(Self::io_err)?;
        Ok(ReplyAttr {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn readlink(&self, _req: Request, path: &OsStr) -> FuseResult<ReplyData> {
        let rel = Self::rel_path(path);
        let real = self
            .resolve_existing(&rel)
            .ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?;
        let target = fs::read_link(&real).map_err(Self::io_err)?;
        Ok(ReplyData {
            data: Bytes::copy_from_slice(target.as_os_str().as_bytes()),
        })
    }

    async fn symlink(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        link_path: &OsStr,
    ) -> FuseResult<ReplyEntry> {
        let rel = Self::join_child(parent, name);
        self.ensure_upper_parent(&rel).map_err(Self::io_err)?;
        let up = self.upper.join(&rel);
        unix_symlink(link_path, &up).map_err(Self::io_err)?;
        self.clear_whiteout(&rel);
        let meta = fs::symlink_metadata(&up).map_err(Self::io_err)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        mode: u32,
        _umask: u32,
    ) -> FuseResult<ReplyEntry> {
        let rel = Self::join_child(parent, name);
        self.ensure_upper_parent(&rel).map_err(Self::io_err)?;
        let up = self.upper.join(&rel);
        fs::create_dir(&up).map_err(Self::io_err)?;
        let _ = fs::set_permissions(&up, fs::Permissions::from_mode(mode & 0o7777));
        self.clear_whiteout(&rel);
        let meta = fs::symlink_metadata(&up).map_err(Self::io_err)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn unlink(&self, _req: Request, parent: &OsStr, name: &OsStr) -> FuseResult<()> {
        let rel = Self::join_child(parent, name);
        let up = self.upper.join(&rel);
        if fs::symlink_metadata(&up).is_ok() {
            fs::remove_file(&up).map_err(Self::io_err)?;
        }
        if fs::symlink_metadata(self.lower.join(&rel)).is_ok() {
            self.mark_whiteout(&rel);
        }
        Ok(())
    }

    async fn rmdir(&self, _req: Request, parent: &OsStr, name: &OsStr) -> FuseResult<()> {
        let rel = Self::join_child(parent, name);
        let up = self.upper.join(&rel);
        if up.is_dir() {
            fs::remove_dir(&up).map_err(Self::io_err)?;
        }
        if self.lower.join(&rel).is_dir() {
            self.mark_whiteout(&rel);
        }
        Ok(())
    }

    async fn rename(
        &self,
        _req: Request,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> FuseResult<()> {
        let src_rel = Self::join_child(origin_parent, origin_name);
        let dst_rel = Self::join_child(parent, name);
        let src_up = self.copy_up(&src_rel).map_err(Self::io_err)?;
        self.ensure_upper_parent(&dst_rel).map_err(Self::io_err)?;
        let dst_up = self.upper.join(&dst_rel);
        fs::rename(&src_up, &dst_up).map_err(Self::io_err)?;
        self.clear_whiteout(&dst_rel);
        if fs::symlink_metadata(self.lower.join(&src_rel)).is_ok() {
            self.mark_whiteout(&src_rel);
        }
        Ok(())
    }

    async fn rename2(
        &self,
        req: Request,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
        _flags: u32,
    ) -> FuseResult<()> {
        self.rename(req, origin_parent, origin_name, parent, name)
            .await
    }

    async fn link(
        &self,
        _req: Request,
        path: &OsStr,
        new_parent: &OsStr,
        new_name: &OsStr,
    ) -> FuseResult<ReplyEntry> {
        let src_rel = Self::rel_path(path);
        let dst_rel = Self::join_child(new_parent, new_name);
        let src_up = self.copy_up(&src_rel).map_err(Self::io_err)?;
        self.ensure_upper_parent(&dst_rel).map_err(Self::io_err)?;
        let dst_up = self.upper.join(&dst_rel);
        fs::hard_link(&src_up, &dst_up).map_err(Self::io_err)?;
        self.clear_whiteout(&dst_rel);
        let meta = fs::symlink_metadata(&dst_up).map_err(Self::io_err)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
        })
    }

    async fn open(&self, _req: Request, path: &OsStr, flags: u32) -> FuseResult<ReplyOpen> {
        let rel = Self::rel_path(path);
        let acc = (flags as i32) & libc::O_ACCMODE;
        let is_write = acc == libc::O_WRONLY || acc == libc::O_RDWR || ((flags as i32) & libc::O_TRUNC) != 0;
        let target = if is_write {
            self.copy_up(&rel).map_err(Self::io_err)?
        } else {
            self.resolve_existing(&rel)
                .ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?
        };
        let mut opts = OpenOptions::new();
        opts.read(acc == libc::O_RDONLY || acc == libc::O_RDWR);
        opts.write(acc == libc::O_WRONLY || acc == libc::O_RDWR);
        if ((flags as i32) & libc::O_TRUNC) != 0 {
            opts.truncate(true);
        }
        if ((flags as i32) & libc::O_APPEND) != 0 {
            opts.append(true);
        }
        let file = opts.open(&target).map_err(Self::io_err)?;
        let fh = self.alloc_fh(file);
        Ok(ReplyOpen { fh, flags: 0 })
    }

    async fn create(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        mode: u32,
        flags: u32,
    ) -> FuseResult<ReplyCreated> {
        let rel = Self::join_child(parent, name);
        self.ensure_upper_parent(&rel).map_err(Self::io_err)?;
        let up = self.upper.join(&rel);
        let acc = (flags as i32) & libc::O_ACCMODE;
        let mut opts = OpenOptions::new();
        opts.create(true);
        opts.read(acc == libc::O_RDONLY || acc == libc::O_RDWR);
        opts.write(acc == libc::O_WRONLY || acc == libc::O_RDWR || acc == libc::O_RDONLY);
        if ((flags as i32) & libc::O_TRUNC) != 0 {
            opts.truncate(true);
        }
        if ((flags as i32) & libc::O_EXCL) != 0 {
            opts.create_new(true);
        }
        opts.mode(mode & 0o7777);
        let file = opts.open(&up).map_err(Self::io_err)?;
        self.clear_whiteout(&rel);
        let meta = file.metadata().map_err(Self::io_err)?;
        let fh = self.alloc_fh(file);
        Ok(ReplyCreated {
            ttl: TTL,
            attr: Self::meta_to_attr(&meta),
            generation: 0,
            fh,
            flags: 0,
        })
    }

    async fn read(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> FuseResult<ReplyData> {
        let file = self
            .get_fh(fh)
            .ok_or_else(|| rfuse3::Errno::from(libc::EBADF))?;
        let mut buf = vec![0u8; size as usize];
        let n = file.read_at(&mut buf, offset).map_err(Self::io_err)?;
        buf.truncate(n);
        Ok(ReplyData {
            data: Bytes::from(buf),
        })
    }

    async fn write(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> FuseResult<ReplyWrite> {
        let file = self
            .get_fh(fh)
            .ok_or_else(|| rfuse3::Errno::from(libc::EBADF))?;
        let n = file.write_at(data, offset).map_err(Self::io_err)?;
        Ok(ReplyWrite { written: n as u32 })
    }

    async fn flush(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        _fh: u64,
        _lock_owner: u64,
    ) -> FuseResult<()> {
        Ok(())
    }

    async fn release(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> FuseResult<()> {
        let mut map = match self.open_files.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        map.remove(&fh);
        Ok(())
    }

    async fn fsync(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        datasync: bool,
    ) -> FuseResult<()> {
        if let Some(file) = self.get_fh(fh) {
            if datasync {
                file.sync_data().map_err(Self::io_err)?;
            } else {
                file.sync_all().map_err(Self::io_err)?;
            }
        }
        Ok(())
    }

    async fn opendir(&self, _req: Request, path: &OsStr, _flags: u32) -> FuseResult<ReplyOpen> {
        let rel = Self::rel_path(path);
        let real = self
            .resolve_existing(&rel)
            .ok_or_else(|| rfuse3::Errno::from(libc::ENOENT))?;
        if !real.is_dir() {
            return Err(rfuse3::Errno::from(libc::ENOTDIR));
        }
        Ok(ReplyOpen { fh: 0, flags: 0 })
    }

    async fn readdir<'a>(
        &'a self,
        _req: Request,
        path: &'a OsStr,
        _fh: u64,
        offset: i64,
    ) -> FuseResult<
        ReplyDirectory<impl futures_util::Stream<Item = FuseResult<DirectoryEntry>> + Send + 'a>,
    > {
        let rel = Self::rel_path(path);
        let mut entries = vec![
            DirectoryEntry {
                kind: FileType::Directory,
                name: OsString::from("."),
                offset: 1,
            },
            DirectoryEntry {
                kind: FileType::Directory,
                name: OsString::from(".."),
                offset: 2,
            },
        ];
        for (idx, (name, attr)) in self
            .merged_dir_entries(&rel)
            .map_err(Self::io_err)?
            .into_iter()
            .enumerate()
        {
            entries.push(DirectoryEntry {
                kind: attr.kind,
                name,
                offset: (idx + 3) as i64,
            });
        }
        let skip = offset.max(0) as usize;
        let iter: Vec<FuseResult<DirectoryEntry>> = entries.into_iter().skip(skip).map(Ok).collect();
        Ok(ReplyDirectory {
            entries: stream::iter(iter),
        })
    }

    async fn readdirplus<'a>(
        &'a self,
        _req: Request,
        path: &'a OsStr,
        _fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> FuseResult<
        ReplyDirectoryPlus<
            impl futures_util::Stream<Item = FuseResult<DirectoryEntryPlus>> + Send + 'a,
        >,
    > {
        let rel = Self::rel_path(path);
        let root_meta = fs::symlink_metadata(&self.upper).map_err(Self::io_err)?;
        let dot_attr = Self::meta_to_attr(&root_meta);
        let mut entries = vec![
            DirectoryEntryPlus {
                kind: FileType::Directory,
                name: OsString::from("."),
                offset: 1,
                attr: dot_attr,
                entry_ttl: TTL,
                attr_ttl: TTL,
            },
            DirectoryEntryPlus {
                kind: FileType::Directory,
                name: OsString::from(".."),
                offset: 2,
                attr: dot_attr,
                entry_ttl: TTL,
                attr_ttl: TTL,
            },
        ];
        for (idx, (name, attr)) in self
            .merged_dir_entries(&rel)
            .map_err(Self::io_err)?
            .into_iter()
            .enumerate()
        {
            entries.push(DirectoryEntryPlus {
                kind: attr.kind,
                name,
                offset: (idx + 3) as i64,
                attr,
                entry_ttl: TTL,
                attr_ttl: TTL,
            });
        }
        let skip = offset as usize;
        let iter: Vec<FuseResult<DirectoryEntryPlus>> =
            entries.into_iter().skip(skip).map(Ok).collect();
        Ok(ReplyDirectoryPlus {
            entries: stream::iter(iter),
        })
    }

    async fn statfs(&self, _req: Request, _path: &OsStr) -> FuseResult<ReplyStatFs> {
        Ok(ReplyStatFs {
            blocks: 10_000_000,
            bfree: 5_000_000,
            bavail: 5_000_000,
            files: 1_000_000,
            ffree: 500_000,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        })
    }

    async fn access(&self, _req: Request, path: &OsStr, _mask: u32) -> FuseResult<()> {
        let rel = Self::rel_path(path);
        if self.resolve_existing(&rel).is_some() {
            Ok(())
        } else {
            Err(rfuse3::Errno::from(libc::ENOENT))
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut ready_file: Option<PathBuf> = None;
    let mut specs: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ready-file" => {
                i += 1;
                ready_file = Some(PathBuf::from(
                    args.get(i).ok_or("--ready-file requires a path")?,
                ));
            }
            "--mount" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or("--mount requires lower::upper::mountpoint")?;
                let parts: Vec<&str> = spec.split("::").collect();
                if parts.len() != 3 {
                    return Err(format!(
                        "invalid --mount spec (expected lower::upper::mount): {spec}"
                    )
                    .into());
                }
                specs.push((
                    PathBuf::from(parts[0]),
                    PathBuf::from(parts[1]),
                    PathBuf::from(parts[2]),
                ));
            }
            other => {
                return Err(format!("unexpected argument: {other}").into());
            }
        }
        i += 1;
    }

    if specs.is_empty() {
        return Err("at least one --mount lower::upper::mountpoint is required".into());
    }

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let mut handles = Vec::with_capacity(specs.len());
    for (lower, upper, mountpoint) in &specs {
        let mut opts = MountOptions::default();
        opts.uid(uid)
            .gid(gid)
            .fs_name("libra-worktree-fuse")
            .force_readdir_plus(true);
        let fs = CopyUpOverlayFs::new(lower.clone(), upper.clone());
        let handle = Session::new(opts)
            .mount_with_unprivileged(fs, mountpoint)
            .await?;
        handles.push((mountpoint.clone(), handle));
    }

    if let Some(rf) = ready_file {
        fs::write(&rf, format!("ready:{}\n", handles.len()))?;
    }

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }

    while let Some((mp, handle)) = handles.pop() {
        if let Err(err) = handle.unmount().await {
            eprintln!("warn: unmount {} returned: {err}", mp.display());
        }
    }
    Ok(())
}

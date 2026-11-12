//! 日志文件：按大小轮转的 `moid.log`，和标准输出（journald）并存。
//!
//! 为什么需要：线上日志只进 journald，而 journald 在这台机器上存在内存里、被同机别的服务刷屏，moid 的日志几个小时就没了。
//! 出了事想看“当时发生了什么”，只剩数据库里的 Bot 事件。这里把日志同时写进数据目录下的文件，重启、重启机器之后还在。
//!
//! - 文件是 `<data_dir>/logs/moid.log`；超过 `max_bytes` 就轮转成 `moid.log.1`、`.2`……，最多保留 `keep` 个旧文件，更老的删掉。
//!   所以磁盘占用有上限（约 `(keep + 1) × max_bytes`）。
//! - 日志写失败（磁盘满、目录没权限）**绝不影响交易**：丢掉这一行，往标准错误提示一次。
//! - 文件权限 0600、目录 0700：日志里有 Bot 名称、品种、告警文字，不该被同机其他用户读到。
//! - 文件里没有 ANSI 颜色码。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use tracing_subscriber::fmt::MakeWriter;

const NAME: &str = "moid.log";

struct Rotating {
    dir: PathBuf,
    max_bytes: u64,
    keep: usize,
    file: Option<File>,
    size: u64,
}

impl Rotating {
    fn path(&self, n: usize) -> PathBuf {
        if n == 0 {
            self.dir.join(NAME)
        } else {
            self.dir.join(format!("{NAME}.{n}"))
        }
    }

    fn open(&mut self) -> io::Result<()> {
        make_dir(&self.dir)?;
        let f = open_append(&self.path(0))?;
        self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let _ = fs::remove_file(self.path(self.keep));
        for n in (1..self.keep).rev() {
            let _ = fs::rename(self.path(n), self.path(n + 1));
        }
        let _ = fs::rename(self.path(0), self.path(1));
        self.open()
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            self.open()?;
        }
        if self.size > 0 && self.size + buf.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if let Some(f) = self.file.as_mut() {
            f.write_all(buf)?;
            self.size += buf.len() as u64;
        }
        Ok(())
    }
}

fn make_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn sink() -> &'static Mutex<Option<Rotating>> {
    static SINK: OnceLock<Mutex<Option<Rotating>>> = OnceLock::new();
    SINK.get_or_init(|| Mutex::new(None))
}

/// 开始写日志文件。`max_mb` 是单个文件的大小上限，`keep` 是保留的旧文件个数（至少 1）。目录建不出来 / 文件打不开会返回错误
pub fn enable(dir: &Path, max_mb: u64, keep: usize) -> io::Result<PathBuf> {
    let mut r = Rotating { dir: dir.to_path_buf(), max_bytes: max_mb.max(1) * 1024 * 1024, keep: keep.max(1), file: None, size: 0 };
    r.open()?;
    let path = r.path(0);
    *sink().lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    Ok(path)
}

/// 交给 `tracing_subscriber` 的写入端。没 `enable` 之前什么也不写
#[derive(Clone, Copy)]
pub struct FileMake;

pub struct FileWriter;

impl<'a> MakeWriter<'a> for FileMake {
    type Writer = FileWriter;
    fn make_writer(&'a self) -> FileWriter {
        FileWriter
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        static WARNED: AtomicBool = AtomicBool::new(false);
        let mut g = sink().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = g.as_mut() {
            if let Err(e) = r.write(buf) {
                // 日志写不进去不能连累交易：丢掉这一行，只在标准错误里说一次
                if !WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!("日志文件写入失败（之后的日志只进标准输出）：{e}");
                }
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("moid-logfile-{tag}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn rot(dir: &Path, max_bytes: u64, keep: usize) -> Rotating {
        Rotating { dir: dir.to_path_buf(), max_bytes, keep, file: None, size: 0 }
    }

    #[test]
    fn it_rotates_by_size_keeps_a_bounded_number_of_files_and_never_splits_a_line() {
        let dir = scratch("rotate");
        let mut r = rot(&dir, 100, 2);
        for i in 0..40 {
            r.write(format!("line {i:03} {}\n", "x".repeat(20)).as_bytes()).unwrap();
        }
        let names: Vec<String> = {
            let mut v: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        assert_eq!(names, ["moid.log", "moid.log.1", "moid.log.2"], "最多一个当前文件 + 2 个旧文件");
        let read = |n: usize| fs::read_to_string(r.path(n)).unwrap();
        // 最新的行在当前文件里；越老的行在越大的编号里；每个文件都只含整行，大小不超过上限
        assert!(read(0).contains("line 039"));
        assert!(read(1).lines().last().unwrap() < read(0).lines().next().unwrap());
        assert!(read(2).lines().last().unwrap() < read(1).lines().next().unwrap());
        for n in 0..=2 {
            let t = read(n);
            assert!(t.len() <= 100 && t.ends_with('\n') && t.lines().all(|l| l.starts_with("line ")), "{n}: {t:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn it_appends_to_an_existing_file_after_a_restart_and_creates_it_private() {
        let dir = scratch("restart");
        {
            let mut r = rot(&dir, 1_000_000, 3);
            r.write(b"first run\n").unwrap();
        }
        let mut r = rot(&dir, 1_000_000, 3);
        r.write(b"second run\n").unwrap();
        assert_eq!(fs::read_to_string(dir.join(NAME)).unwrap(), "first run\nsecond run\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(dir.join(NAME)).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unwritable_location_is_an_error_for_enable_but_never_a_panic_for_logging() {
        // 目录建不出来（父路径是个文件）
        let dir = scratch("bad");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("file");
        fs::write(&blocker, "x").unwrap();
        assert!(enable(&blocker.join("logs"), 1, 1).is_err());
        // 没 enable 成功，写入端是空操作
        let mut w = FileMake.make_writer();
        assert_eq!(w.write(b"hello").unwrap(), 5);
        let _ = fs::remove_dir_all(&dir);
    }
}

//! 日志文件写入器。
//!
//! 存在理由:`tauri-plugin-log` 内置的 `Folder` 目标在启动时打开一次文件句柄并一直持有。
//! 用户在应用运行期间删除 `readbrief.log` 后,写入仍指向已被 unlink 的 inode ——
//! 表现为「删了日志文件、继续用、文件再也没出现过」。本写入器在每次落盘前(节流)检查
//! 文件是否仍然存在且 inode 未变,失效即重新打开,保证删除后立刻重建。
//!
//! 同时接管轮转:插件的 `max_file_size` 只作用于内置 `Folder` 目标,自定义目标不会轮转,
//! 所以这里自己按 5MB 切分并保留最近 3 份。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 单文件上限,超过即轮转
const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// 保留的历史份数
const KEEP: usize = 3;
/// 存在性检查的最小间隔 —— 每条日志都 stat 一次没必要
const CHECK_EVERY: Duration = Duration::from_millis(300);

struct State {
    file: Option<File>,
    written: u64,
    last_check: Instant,
    /// (dev, ino):用来识别「同名文件已被替换」而不仅是「被删除」
    #[cfg(unix)]
    ident: Option<(u64, u64)>,
}

pub struct FileWriter {
    path: PathBuf,
    state: Mutex<State>,
}

impl FileWriter {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(State {
                file: None,
                written: 0,
                last_check: Instant::now(),
                #[cfg(unix)]
                ident: None,
            }),
        }
    }

    /// 文件失效(被删 / 被替换 / 目录被删)时丢弃句柄,下次写入重建
    fn invalidate_if_stale(&self, st: &mut State) {
        let due = st.file.is_none() || st.last_check.elapsed() >= CHECK_EVERY;
        if !due {
            return;
        }
        st.last_check = Instant::now();

        let stale = match fs::metadata(&self.path) {
            Err(_) => true,
            #[cfg(unix)]
            Ok(md) => {
                use std::os::unix::fs::MetadataExt;
                st.ident
                    .map_or(true, |(dev, ino)| dev != md.dev() || ino != md.ino())
            }
            // Windows 上打开中的文件无法被删除/替换,存在即视为有效
            #[cfg(not(unix))]
            Ok(_) => false,
        };
        if stale {
            st.file = None;
            st.written = 0;
            #[cfg(unix)]
            {
                st.ident = None;
            }
        }
    }

    fn open(&self, st: &mut State) {
        if let Some(dir) = self.path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let Ok(file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return;
        };
        // 以磁盘现有长度为准:重建/重开时不能让 written 从 0 起算,否则轮转会失效
        st.written = file.metadata().map(|m| m.len()).unwrap_or(0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            st.ident = file.metadata().ok().map(|m| (m.dev(), m.ino()));
        }
        st.file = Some(file);
    }

    fn rotate(&self, st: &mut State) {
        st.file = None;
        st.written = 0;
        #[cfg(unix)]
        {
            st.ident = None;
        }
        let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("readbrief");
        let bak = self
            .path
            .with_file_name(format!("{stem}_{stamp}.log.bak"));
        let _ = fs::rename(&self.path, &bak);
        prune(&self.path, stem, KEEP);
    }
}

/// 只清理本应用产生的 `<stem>_*.log.bak`,不动目录里的其它文件
fn prune(path: &Path, stem: &str, keep: usize) {
    let Some(dir) = path.parent() else { return };
    let Ok(rd) = fs::read_dir(dir) else { return };
    let prefix = format!("{stem}_");
    let mut baks: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".log.bak"))
        })
        .collect();
    if baks.len() <= keep {
        return;
    }
    // 文件名内含时间戳,字典序即时间序
    baks.sort();
    for old in &baks[..baks.len() - keep] {
        let _ = fs::remove_file(old);
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // 锁中毒不应让日志把业务带崩:取回内部值继续
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        self.invalidate_if_stale(&mut st);
        if st.file.is_none() {
            self.open(&mut st);
        }
        if st.written + buf.len() as u64 > MAX_BYTES {
            self.rotate(&mut st);
            self.open(&mut st);
        }
        if let Some(file) = st.file.as_mut() {
            if file.write_all(buf).and_then(|_| file.flush()).is_ok() {
                st.written += buf.len() as u64;
            } else {
                // 写失败(磁盘满/句柄失效):丢弃句柄,下一条日志重建
                st.file = None;
                #[cfg(unix)]
                {
                    st.ident = None;
                }
            }
        }
        // 日志写失败永不向上传递,避免影响主流程
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(file) = st.file.as_mut() {
            let _ = file.flush();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rb_log_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn recreates_after_delete() {
        let dir = tmp_dir("recreate");
        let path = dir.join("readbrief.log");
        let mut w = FileWriter::new(path.clone());

        w.write_all(b"first\n").unwrap();
        assert!(path.exists());
        fs::remove_file(&path).unwrap();

        // 绕过 300ms 节流:直接把上次检查时间推回过去
        {
            let mut st = w.state.lock().unwrap();
            st.last_check = Instant::now() - CHECK_EVERY - Duration::from_millis(10);
        }
        w.write_all(b"second\n").unwrap();

        assert!(path.exists(), "删除后应自动重建日志文件");
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_and_keeps_recent() {
        let dir = tmp_dir("rotate");
        let path = dir.join("readbrief.log");
        let mut w = FileWriter::new(path.clone());
        w.write_all(b"x").unwrap();

        for _ in 0..(KEEP + 2) {
            {
                let mut st = w.state.lock().unwrap();
                st.written = MAX_BYTES;
            }
            w.write_all(b"y").unwrap();
        }

        let baks = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".log.bak"))
            .count();
        assert!(baks <= KEEP, "轮转后应最多保留 {KEEP} 份,实际 {baks}");
        assert!(path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 复刻 build_log_plugin 的组装方式(外层 dispatch 负责 format,内层挂自定义 writer),
    /// 确认经 `TargetKind::Dispatch` 注入的写入器能拿到**已格式化**的整行文本。
    /// 不安装为全局 logger,直接调 `Log::log`,避免污染其它测试。
    #[test]
    fn dispatch_target_receives_formatted_line() {
        use std::io::Write as _;
        use tauri_plugin_log::fern::Dispatch;

        let dir = tmp_dir("dispatch");
        let path = dir.join("readbrief.log");
        let file_target =
            Dispatch::new().chain(Box::new(FileWriter::new(path.clone())) as Box<dyn Write + Send>);

        let dispatch = Dispatch::new()
            .format(|out, message, record| {
                out.finish(format_args!(
                    "[{}][{}] {}",
                    record.level(),
                    record.target(),
                    message
                ))
            })
            .chain(Dispatch::new().chain(file_target));

        let (_level, logger) = dispatch.into_log();
        logger.log(
            &log::Record::builder()
                .args(format_args!("hello from dispatch"))
                .level(log::Level::Info)
                .target("rb_test")
                .build(),
        );

        let content = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            content.contains("[INFO][rb_test] hello from dispatch"),
            "Dispatch 目标未收到格式化日志,实际内容: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

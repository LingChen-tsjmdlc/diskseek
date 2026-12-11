use diskseek::json::{self, Json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Drop for Fixture {
    /// 删除测试独占创建的目录。
    fn drop(&mut self) {
        if self.0.canonicalize().is_ok_and(|path| path == self.0) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

struct Worker(Child);

impl Drop for Worker {
    /// 回收隔离测试启动的后台进程。
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 执行命令并确认标准输出是一行 JSON。
fn command(config: &Path, args: &[&str]) -> Json {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskseek"));
    let out = cmd.args(args).arg("--config").arg(config).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    json::parse(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap()
}

#[test]
/// 验证建库、常驻查询和重扫通过同一个入口使用同一套 SQLite 数据。
fn cli_build_and_serve_share_the_sqlite_index() {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = Fixture(std::env::temp_dir().canonicalize().unwrap().join(format!("dsk-{unique}")));
    fs::create_dir(&dir.0).unwrap();
    let files = dir.0.join("files");
    fs::create_dir(&files).unwrap();
    fs::write(files.join("合同-1.txt"), b"one").unwrap();
    // The first process was interrupted after creating the index directory.
    let disk = dir.0.join("disk");
    fs::create_dir(&disk).unwrap();

    let path = |name: &str| dir.0.join(name).to_string_lossy().replace('\\', "/");
    let socket = if cfg!(windows) { format!("dsk-{unique}") } else { path("sock") };
    let config = dir.0.join("config.toml");
    fs::write(&config, format!(
        "[scope]\nroots = [\"{}\"]\n[paths]\nsnapshot = \"{}\"\ndisk_index = \"{}\"\nsocket = \"{socket}\"\nservice_record = \"{}\"\nstate = \"{}\"\n[collection]\nnative_collector = false\nmft_first = false\n[output]\nprogress = false\n",
        path("files"), path("legacy.snap"), path("disk"), path("events.log"), path("state"),
    )).unwrap();

    let built = command(&config, &["build"]);
    assert_eq!(built.get("file_count").and_then(Json::as_i64), Some(1));
    assert_eq!(fs::read(disk.join("diskseek-preview-v1")).unwrap(), b"diskseek disk preview v1");
    let stop = Worker(Command::new(env!("CARGO_BIN_EXE_diskseek"))
        .arg("serve").arg("--config").arg(&config)
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let output = Command::new(env!("CARGO_BIN_EXE_diskseek"))
            .arg("status").arg("--config").arg(&config).output().unwrap();
        if output.status.success() {
            let status = json::parse(std::str::from_utf8(&output.stdout).unwrap().trim()).unwrap();
            if status.get("file_count").and_then(Json::as_i64) == Some(1) {
                assert_eq!(status.get("disk_index").and_then(Json::as_str), built.get("disk_index").and_then(Json::as_str));
                break;
            }
        }
        assert!(Instant::now() < deadline, "service did not make its SQLite index available");
        thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(command(&config, &["search", "--text", "合同"]).get("total").and_then(Json::as_i64), Some(1));
    fs::write(files.join("合同-2.txt"), b"two").unwrap();
    let _ = command(&config, &["rescan"]);
    assert_eq!(command(&config, &["search", "--text", "合同"]).get("total").and_then(Json::as_i64), Some(2));
    let stopped = command(&config, &["shutdown"]);
    assert_eq!(stopped.get("stopped").and_then(Json::as_bool), Some(true));
    drop(stop);
    assert!(!dir.0.join("legacy.snap.a").exists());
    assert!(!dir.0.join("legacy.snap.b").exists());
    assert!(!dir.0.join("state").exists());
    for item in fs::read_dir(dir.0.join("disk")).unwrap().map(|item| item.unwrap().path()).filter(|path| path.is_dir()) {
        assert!(item.join("index.sqlite").is_file());
        assert!(!item.join("names.bin").exists());
    }
}

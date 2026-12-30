use std::os::unix::ffi::OsStrExt;

use frt_shm::MmapSegment;

const CHILD_TEST_NAME: &str = "child_shm_reader";
const ENV_PATH: &str = "FRT_SHM_CHILD_PATH";
const ENV_OUT: &str = "FRT_SHM_CHILD_OUT";

#[test]
fn cross_process_read_write() {
    let mut seg = MmapSegment::create(8).expect("create shm segment");
    let path = seg.path().to_str().expect("utf8 path").to_owned();
    seg.as_mut_slice()[..5].copy_from_slice(b"xproc");

    let mut out_file = std::env::temp_dir().join(format!(
        "frt-shm-xproc-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("t")
    ));
    out_file.set_extension(std::ffi::OsStr::from_bytes(b"bin-\xff"));
    let _ = std::fs::remove_file(&out_file);

    let out = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--ignored", "--exact", CHILD_TEST_NAME])
        .env(ENV_PATH, format!("\u{2002}{path} "))
        .env(ENV_OUT, &out_file)
        .output()
        .expect("spawn child");

    assert!(
        out.status.success(),
        "child failed: stdout=\n{}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let got = std::fs::read(&out_file).expect("read child output");
    assert_eq!(got, b"xproc");
    let _ = std::fs::remove_file(out_file);
}

#[test]
#[ignore = "helper for cross_process_read_write; only invoked as a child process"]
fn child_shm_reader() {
    let Some(path) = frt_shm::env_non_empty(ENV_PATH) else {
        return;
    };
    let Some(out_path) = frt_shm::env_non_empty_os(ENV_OUT) else {
        return;
    };

    let seg = MmapSegment::open(&path).expect("open segment");
    // Reserve the first free name in this child's counter sequence.
    let pid = std::process::id();
    let occupied = (0..=u64::MAX)
        .map(|n| seg.path().with_file_name(format!("tapa_{pid}_{n}")))
        .find(|path| !path.exists())
        .unwrap();
    std::fs::hard_link(seg.path(), &occupied).expect("reserve the old segment name");
    let fresh = MmapSegment::create(16);
    std::fs::remove_file(&occupied).expect("the old name was left intact");
    let fresh = fresh.expect("skip the occupied name");
    assert_ne!(fresh.path(), occupied);

    let bytes = &seg.as_slice()[..5];
    std::fs::write(out_path, bytes).expect("write child output");
}

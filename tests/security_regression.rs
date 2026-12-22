//! 安全回归：模拟被攻陷/恶意的虚拟机端，验证宿主机端对路径穿越、篡改、超大包、
//! 错误密钥与收件箱覆盖攻击的防护；同时验证虚拟机端只按不透明短 ID 访问下载目录。

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use vmferry::crypto::{generate_keypair, guest_handshake, host_handshake, SecureStream};
use vmferry::host::client::HostClient;
use vmferry::host::landing::{load_ledger, LandingTxn};
use vmferry::protocol::{
    ActOutcome, BlobBegin, BlobEnd, ControlInfo, ControlStep, ControlWindowInfo, ErrorCode,
    ErrorPayload, FileBegin, FileEnd, FrameKind, GuestRequest, GuestResponse, ObserveMeta,
    ShellOutput, UiaAction, UiaNodeInfo, UiaRect, MAX_CHUNK_PLAINTEXT, MAX_CLIPBOARD_GET_CHARS,
    MAX_SHELL_OUTPUT_CHARS,
};
use vmferry::sanitize::{is_sha256_hex, sanitize_filename, sha256_hex};
use vmferry::win::motw::{has_valid_motw, write_and_verify_motw};
use vmferry::win::process::sample_process_io;
use vmferry::win::watcher::start_directory_watcher;

fn scripted_guest<F>(keys: &Keys, script: F) -> (SocketAddr, std::thread::JoinHandle<()>)
where
    F: FnOnce(SecureStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let guest_private = keys.guest_priv;
    let host_public = keys.host_pub;
    let join = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        if let Ok(secure) = guest_handshake(stream, &guest_private, &host_public) {
            script(secure);
        }
    });
    (addr, join)
}

fn next_request(stream: &mut SecureStream) -> (u32, GuestRequest) {
    let frame = stream.recv_frame().expect("读取宿主机请求帧失败");
    assert_eq!(frame.kind, FrameKind::ControlJson);
    assert_eq!(frame.seq, 0);
    let req: GuestRequest = serde_json::from_slice(&frame.payload).expect("请求 JSON 无效");
    (frame.request_id, req)
}

fn send_json<T: serde::Serialize>(stream: &mut SecureStream, kind: FrameKind, id: u32, seq: u32, value: &T) {
    let payload = serde_json::to_vec(value).unwrap();
    let _ = stream.send_frame(kind, id, seq, &payload);
}

fn send_file_frames(
    stream: &mut SecureStream,
    req_id: u32,
    name: &str,
    data: &[u8],
    declared_sha: &str,
    chunks: &[&[u8]],
) {
    send_json(
        stream,
        FrameKind::FileBegin,
        req_id,
        0,
        &FileBegin {
            name: name.to_string(),
            size: data.len() as u64,
            sha256: declared_sha.to_string(),
            modified_unix_ms: 0,
        },
    );
    let mut seq = 1u32;
    for chunk in chunks {
        let _ = stream.send_frame(FrameKind::FileChunk, req_id, seq, chunk);
        seq += 1;
    }
    send_json(
        stream,
        FrameKind::FileEnd,
        req_id,
        seq,
        &FileEnd {
            size: data.len() as u64,
            sha256: declared_sha.to_string(),
        },
    );
}

fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[255, 0, 0, 255]).unwrap();
    }
    out
}

fn send_blob_frames(
    stream: &mut SecureStream,
    req_id: u32,
    png: &[u8],
    width: u32,
    height: u32,
    control: Option<ObserveMeta>,
) {
    let digest = sha256_hex(png);
    send_json(
        stream,
        FrameKind::BlobBegin,
        req_id,
        0,
        &BlobBegin {
            mime: "image/png".into(),
            size: png.len() as u64,
            sha256: digest.clone(),
            image_width: width,
            image_height: height,
            control,
        },
    );
    let _ = stream.send_frame(FrameKind::BlobChunk, req_id, 1, png);
    send_json(
        stream,
        FrameKind::BlobEnd,
        req_id,
        2,
        &BlobEnd {
            size: png.len() as u64,
            sha256: digest,
        },
    );
}

fn make_client(addr: SocketAddr, dir: &Path, keys: &Keys) -> HostClient {
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let cfg = default_host_config(addr, &inbox, &state, keys);
    HostClient::new(cfg).unwrap()
}

fn inbox_entries(inbox: &Path) -> BTreeSet<String> {
    fs::read_dir(inbox)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn ads_text(path: &Path) -> String {
    fs::read_to_string(format!("{}:Zone.Identifier", path.display())).unwrap()
}

// ---------------------------------------------------------------------------
// 宿主机零信任落盘
// ---------------------------------------------------------------------------

#[test]
fn malicious_traversal_and_ads_filename_cannot_escape_inbox() {
    let keys = make_keys();
    let dir = test_dir("sec-traversal");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let data = b"payload-with-traversal-and-ads".to_vec();
    let digest = sha256_hex(&data);
    let data_for_guest = data.clone();
    let digest_for_guest = digest.clone();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, req) = next_request(&mut s);
        assert!(matches!(req, GuestRequest::Pull { .. }));
        let evil_name = "..\\..\\..\\outside\\evil\u{202E}.mp4:Zone.Identifier";
        send_file_frames(
            &mut s,
            id,
            evil_name,
            &data_for_guest,
            &digest_for_guest,
            &[&data_for_guest[..5], &data_for_guest[5..]],
        );
    });
    let client = make_client(addr, &dir, &keys);
    let published = client.pull("f-abcdefgh", &inbox).unwrap();
    join.join().unwrap();

    assert_eq!(published.sha256, digest);
    assert_eq!(published.size_bytes, data.len() as u64);
    assert_eq!(published.path.parent().unwrap(), inbox.as_path());
    assert!(!published.file_name.contains(['/', '\\', ':', '\u{202E}']));
    assert_eq!(published.file_name, sanitize_filename(&published.file_name, 100));
    assert_eq!(fs::read(&published.path).unwrap(), data);
    assert!(published.file_name.ends_with(".mp4_Zone.Identifier"));
    assert!(has_valid_motw(&published.path));
    let motw = ads_text(&published.path);
    assert!(motw.contains("[ZoneTransfer]"));
    assert!(motw.contains("ZoneId=3"));
    assert!(!dir.join("outside").exists());
    assert!(!dir.parent().unwrap().join("outside").exists());
    assert_eq!(inbox_entries(&inbox).len(), 1);
}

#[test]
fn existing_inbox_file_is_never_overwritten() {
    let keys = make_keys();
    let dir = test_dir("sec-overwrite");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    fs::write(inbox.join("report.txt"), b"ORIGINAL").unwrap();
    let data = b"NEW-CONTENT".to_vec();
    let digest = sha256_hex(&data);

    let d1 = data.clone();
    let h1 = digest.clone();
    let (addr1, join1) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_file_frames(&mut s, id, "..\\report.txt", &d1, &h1, &[&d1]);
    });
    let client1 = make_client(addr1, &dir, &keys);
    let first = client1.pull("f-abcdefgh", &inbox).unwrap();
    join1.join().unwrap();
    assert_eq!(first.path, inbox.join("report (1).txt"));
    assert_eq!(fs::read(inbox.join("report.txt")).unwrap(), b"ORIGINAL");
    assert_eq!(fs::read(&first.path).unwrap(), data);
    assert!(has_valid_motw(&first.path));

    let d2 = data.clone();
    let h2 = digest.clone();
    let (addr2, join2) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_file_frames(&mut s, id, "report.txt", &d2, &h2, &[&d2]);
    });
    let client2 = make_client(addr2, &dir, &keys);
    let second = client2.pull("f-abcdefgh", &inbox).unwrap();
    join2.join().unwrap();
    assert_eq!(second.path, inbox.join("report (2).txt"));
    assert_eq!(fs::read(inbox.join("report.txt")).unwrap(), b"ORIGINAL");
    assert_eq!(fs::read(&second.path).unwrap(), data);
    assert!(has_valid_motw(&second.path));
    assert_eq!(inbox_entries(&inbox).len(), 3);
}

#[test]
fn tampered_content_is_rejected_and_partial_file_removed() {
    let keys = make_keys();
    let dir = test_dir("sec-tamper");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let original = b"trusted-bytes-original".to_vec();
    let declared = sha256_hex(&original);
    let tampered = b"evil-bytes--tampered".to_vec();
    let h = declared.clone();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        // 内容被替换但摘要仍声明原始哈希，且结束帧也撒谎为同一哈希。
        send_file_frames(&mut s, id, "movie.mp4", &tampered, &h, &[&tampered[..7], &tampered[7..]]);
    });
    let client = make_client(addr, &dir, &keys);
    let err = client.pull("f-abcdefgh", &inbox).unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "integrity_failed");
    assert!(inbox_entries(&inbox).is_empty(), "临时文件或半成品必须被清理");
}

#[test]
fn declared_size_over_host_limit_is_rejected_before_creating_temp_file() {
    let keys = make_keys();
    let dir = test_dir("sec-too-large");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::FileBegin,
            id,
            0,
            &FileBegin {
                name: "huge.bin".into(),
                size: 4096,
                sha256: sha256_hex(b"x"),
                modified_unix_ms: 0,
            },
        );
        // 保持连接，直到宿主机读完开始帧后主动拒绝并断开。
        let _ = s.recv_frame();
    });
    let mut cfg = default_host_config(addr, &inbox, &state, &keys);
    cfg.max_transfer_bytes = 1024;
    let client = HostClient::new(cfg).unwrap();
    let err = client.pull("f-abcdefgh", &inbox).unwrap_err();
    let _ = join.join();
    assert_eq!(err.code, "file_too_large");
    assert!(inbox_entries(&inbox).is_empty());
}

#[test]
fn chunk_exceeding_declared_size_is_rejected_without_disk_writes() {
    let keys = make_keys();
    let dir = test_dir("sec-chunk-overflow");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let small = b"12345678".to_vec();
    let declared = sha256_hex(&small);
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::FileBegin,
            id,
            0,
            &FileBegin {
                name: "small.bin".into(),
                size: 8,
                sha256: declared.clone(),
                modified_unix_ms: 0,
            },
        );
        // 声明仅 8 字节，却发送一个 60000 字节分片。
        let big = vec![b'A'; MAX_CHUNK_PLAINTEXT];
        let _ = s.send_frame(FrameKind::FileChunk, id, 1, &big);
        send_json(
            &mut s,
            FrameKind::FileEnd,
            id,
            2,
            &FileEnd {
                size: 8,
                sha256: declared.clone(),
            },
        );
    });
    let client = make_client(addr, &dir, &keys);
    let err = client.pull("f-abcdefgh", &inbox).unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");
    assert!(inbox_entries(&inbox).is_empty());
}

#[test]
fn truncated_file_stream_cleans_partial_temp_file() {
    let keys = make_keys();
    let dir = test_dir("sec-truncated");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let data = vec![b'Z'; 100];
    let digest = sha256_hex(&data);
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::FileBegin,
            id,
            0,
            &FileBegin {
                name: "partial.bin".into(),
                size: 100,
                sha256: digest.clone(),
                modified_unix_ms: 0,
            },
        );
        let _ = s.send_frame(FrameKind::FileChunk, id, 1, &data[..10]);
        // 不发 FileEnd，直接断开。
    });
    let client = make_client(addr, &dir, &keys);
    let err = client.pull("f-abcdefgh", &inbox).unwrap_err();
    join.join().unwrap();
    assert!(
        matches!(err.code, "network_error" | "timeout" | "protocol_error"),
        "unexpected code {}",
        err.code
    );
    assert!(inbox_entries(&inbox).is_empty());
}

#[test]
fn blocked_extension_policy_refuses_landing_before_any_temp_file() {
    let keys = make_keys();
    let dir = test_dir("sec-blocked-ext");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::FileBegin,
            id,
            0,
            &FileBegin {
                name: "setup.exe".into(),
                size: 4,
                sha256: sha256_hex(b"data"),
                modified_unix_ms: 0,
            },
        );
        let _ = s.recv_frame();
    });
    let mut cfg = default_host_config(addr, &inbox, &state, &keys);
    cfg.blocked_extensions = vec![".exe".into()];
    let client = HostClient::new(cfg).unwrap();
    let err = client.pull("f-abcdefgh", &inbox).unwrap_err();
    let _ = join.join();
    assert_eq!(err.code, "blocked_file_type");
    assert!(inbox_entries(&inbox).is_empty());
}

#[test]
fn wrong_guest_static_key_is_rejected_before_application_request() {
    let keys = make_keys();
    let dir = test_dir("sec-wrong-guest-key");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (addr, join) = scripted_guest(&keys, |mut s| {
        // 宿主机若在认证失败后仍发送应用数据，这里就会读到；用超时避免测试挂起。
        let _ = s.set_timeouts(Some(Duration::from_millis(600)), Some(Duration::from_millis(600)));
        assert!(s.recv_frame().is_err(), "认证失败后宿主机不得发送应用帧");
    });
    let mut cfg = default_host_config(addr, &inbox, &state, &keys);
    let (_, wrong_pub) = generate_keypair().unwrap();
    cfg.guest_public_key = hex::encode(wrong_pub);
    let client = HostClient::new(cfg).unwrap();
    let err = client.list().unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "peer_auth_failed");
    assert!(inbox_entries(&inbox).is_empty());
}

#[test]
fn malformed_control_json_and_absurd_blob_size_are_rejected() {
    let keys = make_keys();
    let dir = test_dir("sec-bad-control");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        let _ = s.send_frame(FrameKind::ControlJson, id, 0, b"{not-json");
    });
    let cfg = default_host_config(addr, &inbox, &state, &keys);
    let err = HostClient::new(cfg).unwrap().list().unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::BlobBegin,
            id,
            0,
            &BlobBegin {
                mime: "image/png".into(),
                size: 100 * 1024 * 1024,
                sha256: sha256_hex(b"png"),
                image_width: 640,
                image_height: 480,
                control: None,
            },
        );
        let _ = s.recv_frame();
    });
    let cfg = default_host_config(addr, &inbox, &state, &keys);
    let err = HostClient::new(cfg)
        .unwrap()
        .capture("w-abcdefgh")
        .unwrap_err();
    let _ = join.join();
    assert_eq!(err.code, "protocol_error");
}

#[test]
fn ledger_rejects_tampered_physical_filenames() {
    let dir = test_dir("sec-ledger");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let bad = serde_json::json!({
        "version": 1,
        "records": [{
            "inbox_id": "i-abcdefgh",
            "file_name": "..\\escape.txt",
            "size_bytes": 1,
            "sha256": "a".repeat(64),
            "motw_verified": true,
            "created_unix_ms": 1,
            "category": "other",
            "source_id": "f-abcdefgh"
        }]
    });
    fs::write(state.join("ledger.json"), serde_json::to_vec(&bad).unwrap()).unwrap();
    let err = load_ledger(&state).unwrap_err();
    assert_eq!(err.code, "ledger_error");

    let reserved = serde_json::json!({
        "version": 1,
        "records": [{
            "inbox_id": "i-abcdefgh",
            "file_name": "CON.txt",
            "size_bytes": 1,
            "sha256": "a".repeat(64),
            "motw_verified": true,
            "created_unix_ms": 1,
            "category": "other",
            "source_id": "f-abcdefgh"
        }]
    });
    fs::write(state.join("ledger.json"), serde_json::to_vec(&reserved).unwrap()).unwrap();
    assert_eq!(load_ledger(&state).unwrap_err().code, "ledger_error");
}

#[test]
fn motw_requires_ads_capable_volume_and_roundtrips() {
    let dir = test_dir("sec-motw");
    let file = dir.join("sample.bin");
    fs::write(&file, b"data").unwrap();
    assert!(!has_valid_motw(&file));
    write_and_verify_motw(&file).unwrap();
    assert!(has_valid_motw(&file));
    let text = ads_text(&file);
    assert!(text.contains("ZoneId=3"));
    assert_eq!(fs::read(&file).unwrap(), b"data");
}

#[test]
fn malicious_begin_name_is_sanitized_before_temp_or_publish_paths() {
    let dir = test_dir("sec-name");
    let inbox = dir.join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let raw = "C:\\Windows\\System32\\..\\..\\evil<>.txt:Stream";
    let data = b"abc";
    let hash = sha256_hex(data);
    let mut txn = LandingTxn::begin(&inbox, 1024, raw, data.len() as u64, &hash, &[]).unwrap();
    txn.write_chunk(data).unwrap();
    let published = txn
        .finish(&FileEnd {
            size: data.len() as u64,
            sha256: hash.clone(),
        })
        .unwrap();
    assert_eq!(published.path.parent().unwrap(), inbox.as_path());
    assert_eq!(published.file_name, "evil__.txt_Stream");
    assert!(is_sha256_hex(&published.sha256));
    assert!(has_valid_motw(&published.path));
}

// ---------------------------------------------------------------------------
// 虚拟机端边界与事件驱动组件
// ---------------------------------------------------------------------------

fn raw_request(addr: SocketAddr, keys: &Keys, request: &GuestRequest) -> ErrorPayload {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut secure = host_handshake(stream, &keys.host_priv, &keys.guest_pub).unwrap();
    let payload = serde_json::to_vec(request).unwrap();
    secure.send_frame(FrameKind::ControlJson, 99, 0, &payload).unwrap();
    let frame = secure.recv_frame().unwrap();
    assert_eq!(frame.kind, FrameKind::Error, "预期虚拟机端返回错误帧");
    serde_json::from_slice::<ErrorPayload>(&frame.payload).unwrap()
}

#[test]
fn guest_rejects_forged_ids_and_arbitrary_paths_without_touching_outside_file() {
    let keys = make_keys();
    let dir = test_dir("sec-guest-boundary");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let outside = dir.join("outside-secret.txt");
    fs::write(&outside, b"DO-NOT-TOUCH").unwrap();
    let cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    let guest = RunningGuest::start(cfg);

    let path_attempt = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Delete {
            file_id: "..\\outside-secret.txt".into(),
        },
    );
    assert_eq!(path_attempt.code, ErrorCode::BadRequest);
    let pull_attempt = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Pull {
            file_id: "..\\outside-secret.txt".into(),
        },
    );
    assert_eq!(pull_attempt.code, ErrorCode::BadRequest);
    let forged_delete = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Delete {
            file_id: "f-abcdefgh".into(),
        },
    );
    assert_eq!(forged_delete.code, ErrorCode::NotFound);
    let forged_pull = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Pull {
            file_id: "f-abcdefgh".into(),
        },
    );
    assert_eq!(forged_pull.code, ErrorCode::NotFound);
    let bad_window = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Capture {
            window_id: "C:\\Windows\\explorer.exe".into(),
        },
    );
    assert_eq!(bad_window.code, ErrorCode::BadRequest);
    let bad_link = raw_request(
        guest.addr,
        &keys,
        &GuestRequest::Submit {
            url: "https://example.com/a\nInjected: yes".into(),
            downloader: None,
        },
    );
    assert_eq!(bad_link.code, ErrorCode::InvalidUrl);
    assert_eq!(fs::read(&outside).unwrap(), b"DO-NOT-TOUCH");
}

#[test]
fn active_marker_blocks_completion_even_when_preallocated_size_looks_final() {
    let keys = make_keys();
    let dir = test_dir("monitor-marker");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let data = vec![0x5Au8; 128 * 1024];
    let target = downloads.join("预分配电影.mp4");
    fs::write(&target, &data).unwrap();
    fs::write(downloads.join("预分配电影.mp4.xltd"), b"").unwrap();
    let mut cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    // 进程监控需显式配置进程名；使用一个当前不会运行的名称，以隔离目录/标记判定逻辑。
    cfg.process_names = vec!["vmferry-no-such-downloader.exe".into()];
    let guest = RunningGuest::start(cfg);
    let hcfg = default_host_config(guest.addr, &inbox, &state, &keys);
    let client = HostClient::new(hcfg).unwrap();

    let first = client.list().unwrap();
    assert!(first.watcher_active);
    let task = first
        .tasks
        .iter()
        .find(|t| t.name == "预分配电影.mp4")
        .expect("应识别出带活动标记的任务");
    assert!(task.has_active_marker);
    assert_eq!(task.size_bytes, data.len() as u64);
    assert_ne!(task.state, vmferry::protocol::DownloadState::Complete);
    assert_eq!(task.reason, vmferry::protocol::TaskReason::ActiveMarker);
    let remote_id = task.remote_id.clone();

    std::thread::sleep(Duration::from_millis(1300));
    let still = client.list().unwrap();
    let task = still.tasks.iter().find(|t| t.remote_id == remote_id).unwrap();
    assert_ne!(task.state, vmferry::protocol::DownloadState::Complete);
    assert!(task.has_active_marker);
    let err = client.pull(&remote_id, &inbox).unwrap_err();
    assert_eq!(err.code, "not_complete");
    assert!(inbox_entries(&inbox).is_empty());

    // 下载器移除占位标记后，仍需完整经过静默观察期才可完工。
    fs::remove_file(downloads.join("预分配电影.mp4.xltd")).unwrap();
    let immediate = client.list().unwrap();
    let task = immediate.tasks.iter().find(|t| t.remote_id == remote_id).unwrap();
    assert_ne!(task.state, vmferry::protocol::DownloadState::Complete);
    std::thread::sleep(Duration::from_millis(1300));
    let completed = client.list().unwrap();
    let task = completed.tasks.iter().find(|t| t.remote_id == remote_id).unwrap();
    assert_eq!(task.state, vmferry::protocol::DownloadState::Complete);
    assert!(!task.stalled);
    let published = client.pull(&remote_id, &inbox).unwrap();
    assert_eq!(fs::read(&published.path).unwrap(), data);
    assert!(has_valid_motw(&published.path));
    assert_eq!(published.file_name, "预分配电影.mp4");
    drop(guest);
}

#[test]
fn directory_watcher_reports_events_without_polling() {
    let dir = test_dir("watcher");
    let (log, active) = start_directory_watcher(&dir).unwrap();
    // 给监听线程一点时间进入阻塞式 ReadDirectoryChangesW；这只是测试同步，
    // 生产环境的首次扫描会保守地重新开始静默观察期，不依赖这一瞬间的事件。
    std::thread::sleep(Duration::from_millis(150));
    fs::write(dir.join("new-file.txt"), b"x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if log.event_time("new-file.txt").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "目录事件未在 3 秒内到达");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(active.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn process_io_sampler_reads_current_test_process() {
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_string_lossy().into_owned();
    let set = sample_process_io(&[name], Duration::from_millis(60));
    let me = std::process::id();
    let sample = set
        .processes
        .iter()
        .find(|p| p.pid == me)
        .expect("应采样到当前测试进程");
    assert!(sample.io_accessible);
    assert_eq!(set.io_unknown_processes, 0);
}

#[test]
fn host_execution_path_has_no_listening_socket_code() {
    let host_sources = [
        ("host/mod.rs", include_str!("../src/host/mod.rs")),
        ("host/client.rs", include_str!("../src/host/client.rs")),
        ("host/session.rs", include_str!("../src/host/session.rs")),
        ("host/mcp.rs", include_str!("../src/host/mcp.rs")),
        ("host/landing.rs", include_str!("../src/host/landing.rs")),
        ("host/ocr.rs", include_str!("../src/host/ocr.rs")),
        ("host/cli.rs", include_str!("../src/host/cli.rs")),
        ("bin/vmferry-host.rs", include_str!("../src/bin/vmferry-host.rs")),
    ];
    for (name, source) in host_sources {
        for forbidden in ["TcpListener", ".listen(", "fn bind", "UdpSocket", "UnixListener"] {
            assert!(
                !source.contains(forbidden),
                "{name} 不应包含监听套接字相关代码：{forbidden}"
            );
        }
    }
    // 宿主机端只使用出站 connect_timeout；MCP 使用标准输入输出。
    assert!(include_str!("../src/host/client.rs").contains("TcpStream::connect_timeout"));
    assert!(include_str!("../src/host/mcp.rs").contains("stdin.lock()"));
    assert!(include_str!("../src/host/mcp.rs").contains("stdout.lock()"));
}

// ---------------------------------------------------------------------------
// 虚拟机桌面控制：宿主机端不信任恶意/被攻陷虚拟机端的响应
// ---------------------------------------------------------------------------

#[test]
fn guest_control_capabilities_and_window_list_are_strictly_validated() {
    let keys = make_keys();
    let dir = test_dir("sec-control-caps");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, req) = next_request(&mut s);
        assert!(matches!(
            req,
            GuestRequest::Control {
                action: vmferry::protocol::ControlAction::Capabilities {}
            }
        ));
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlInfo {
                info: ControlInfo {
                    enabled: true,
                    screen_width: 99_999,
                    screen_height: 600,
                    max_steps: 24,
                    max_seconds: 30,
                    max_text_bytes: 4096,
                    monitors: Vec::new(),
                    virtual_screen_x: 0,
                    virtual_screen_y: 0,
                    virtual_screen_width: 0,
                    virtual_screen_height: 0,
                    frame_ttl_secs: 1800,
                    max_frames: 64,
                    max_uia_nodes: 200,
                },
            },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_capabilities()
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let duplicate = ControlWindowInfo {
        window_id: "w-aaaaaaaa".into(),
        x: 0,
        y: 0,
        width: 640,
        height: 480,
        pid: 1234,
        minimized: false,
        foreground: false,
    };
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlWindows {
                windows: vec![duplicate.clone(), duplicate],
            },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_windows()
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");
}

#[test]
fn guest_control_observe_forged_metadata_and_act_outcome_are_rejected() {
    let keys = make_keys();
    let dir = test_dir("sec-control-observe");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    let png = tiny_png();
    let png_for_guest = png.clone();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, req) = next_request(&mut s);
        assert!(matches!(
            req,
            GuestRequest::Control {
                action: vmferry::protocol::ControlAction::Observe { .. }
            }
        ));
        let meta = ObserveMeta {
            frame_id: "v-aaaaaaaa".into(),
            // 请求的是桌面帧（window_id=None），恶意虚拟机却声称来自某个窗口。
            window_id: Some("w-aaaaaaaa".into()),
            origin_x: 0,
            origin_y: 0,
            screen_width: 800,
            screen_height: 600,
            cursor_x: None,
            cursor_y: None,
            cursor_visible: false,
        };
        send_blob_frames(&mut s, id, &png_for_guest, 1, 1, Some(meta));
    });
    let err = make_client(addr, &dir, &keys)
        .control_observe(None)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    // PNG IHDR 实际宽高必须与 BlobBegin 声明一致（防止用伪造尺寸让 AI 点错坐标）。
    let forged_png = tiny_png();
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        let meta = ObserveMeta {
            frame_id: "v-aaaaaaaa".into(),
            window_id: None,
            origin_x: 0,
            origin_y: 0,
            screen_width: 2,
            screen_height: 2,
            cursor_x: None,
            cursor_y: None,
            cursor_visible: false,
        };
        send_blob_frames(&mut s, id, &forged_png, 2, 2, Some(meta));
    });
    let err = make_client(addr, &dir, &keys)
        .control_observe(None)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "integrity_failed");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlAct {
                outcome: ActOutcome {
                    completed: true,
                    applied_steps: 0,
                    total_steps: 1,
                    failed_step: None,
                    error_code: None,
                },
            },
        );
        let _ = s.recv_frame();
    });
    let steps = vec![ControlStep::Wait { ms: 1 }];
    let err = make_client(addr, &dir, &keys)
        .control_act("v-aaaaaaaa", &steps)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlLaunched { pid: 0 },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_launch(r"C:\Windows\System32\notepad.exe", &[], None)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");
}

#[test]
fn control_client_rejects_invalid_actions_and_ids_before_connecting() {
    let keys = make_keys();
    let dir = test_dir("sec-control-args");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();
    // 不可达端口：若参数校验失效，错误码会是 network_error/timeout 而不是 invalid_argument。
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let client = make_client(addr, &dir, &keys);
    assert_eq!(
        client.control_observe(Some("w-bad")).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_observe(Some("not-an-id")).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_act("v-abcdefgh", &[])
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    let too_many_text = vec![ControlStep::Type {
        text: "a".repeat(vmferry::protocol::MAX_CONTROL_TEXT_BYTES + 1),
    }];
    assert_eq!(
        client
            .control_act("v-abcdefgh", &too_many_text)
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_launch("notepad.exe", &[], None)
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_launch(
                r"C:\Windows\System32\cmd.exe",
                &["x".repeat(vmferry::protocol::MAX_CONTROL_ARG_BYTES + 1)],
                None,
            )
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_launch(r"C:\Windows\System32\cmd.exe", &[], Some("relative"))
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_uia_tree("w-bad", 10).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_uia_tree("w-abcdefgh", 201).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_uia_act("u-bad", UiaAction::Invoke, None).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_uia_act("u-abcdefgh", UiaAction::SetValue, None)
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_shell("", None, None).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client.control_shell("echo x", None, Some(99)).unwrap_err().code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_shell("echo x", Some("relative"), None)
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_shell(&"a".repeat(vmferry::protocol::MAX_SHELL_COMMAND_BYTES + 1), None, None)
            .unwrap_err()
            .code,
        "invalid_argument"
    );
    assert_eq!(
        client
            .control_clipboard_set(&"a".repeat(vmferry::protocol::MAX_CLIPBOARD_BYTES + 1))
            .unwrap_err()
            .code,
        "invalid_argument"
    );
}

#[test]
fn guest_uia_shell_and_clipboard_responses_are_strictly_validated() {
    let keys = make_keys();
    let dir = test_dir("sec-control-full");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlUiaTree {
                nodes: vec![UiaNodeInfo {
                    node_id: "u-aaaaaaaa".into(),
                    depth: 0,
                    control_type: "button".into(),
                    name: "ok".into(),
                    automation_id: String::new(),
                    value: None,
                    enabled: true,
                    offscreen: false,
                    focused: false,
                    focusable: true,
                    bounds: UiaRect {
                        x: 0,
                        y: 0,
                        width: 10,
                        height: 10,
                    },
                    actions: vec!["evil_action".into()],
                }],
                truncated: false,
                window_origin: None,
            },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_uia_tree("w-aaaaaaaa", 10)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlShell {
                output: ShellOutput {
                    exit_code: Some(0),
                    stdout: "a".repeat(MAX_SHELL_OUTPUT_CHARS + 1),
                    stderr: String::new(),
                    timed_out: false,
                    truncated: false,
                    duration_ms: 1,
                },
            },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_shell("Write-Output x", None, None)
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlClipboard {
                text: "a".repeat(MAX_CLIPBOARD_GET_CHARS + 1),
                truncated: true,
            },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_clipboard_get()
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");

    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlClipboardSet { chars: 99 },
        );
        let _ = s.recv_frame();
    });
    let err = make_client(addr, &dir, &keys)
        .control_clipboard_set("hello")
        .unwrap_err();
    join.join().unwrap();
    assert_eq!(err.code, "protocol_error");
}

#[test]
fn shell_request_extends_connection_timeout_beyond_default_io() {
    let keys = make_keys();
    let dir = test_dir("sec-shell-wire-timeout");
    let (addr, join) = scripted_guest(&keys, move |mut s| {
        let (id, _) = next_request(&mut s);
        // 默认测试配置 io_timeout_ms=5000；慢于它但远小于请求的 12000ms Shell 超时。
        std::thread::sleep(Duration::from_millis(6200));
        send_json(
            &mut s,
            FrameKind::ControlJson,
            id,
            0,
            &GuestResponse::ControlShell {
                output: ShellOutput {
                    exit_code: Some(0),
                    stdout: "slow guest ok".into(),
                    stderr: String::new(),
                    timed_out: false,
                    truncated: false,
                    duration_ms: 6200,
                },
            },
        );
        let _ = s.recv_frame();
    });
    let client = make_client(addr, &dir, &keys);
    let output = client
        .control_shell("Write-Output slow", None, Some(12_000))
        .expect("Shell 请求应按请求超时放宽连接读写超时，而不是在默认 io_timeout_ms 处断开");
    assert_eq!(output.exit_code, Some(0));
    assert!(output.stdout.contains("slow guest ok"));
    join.join().unwrap();
}

#[test]
fn monitor_blocks_completion_without_process_config_or_complete_scan() {
    // 1) 未配置任何 process_names/downloaders 时，不接受“无 I/O 监控”的完工判定。
    let keys = make_keys();
    let dir = test_dir("monitor-no-proc");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("inbox");
    let state = dir.join("state");
    for d in [&downloads, &inbox, &state] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(downloads.join("manual.bin"), b"manual-download").unwrap();
    let mut cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    cfg.settle_secs = 1;
    cfg.stall_secs = 4;
    assert!(cfg.process_names.is_empty());
    let guest = RunningGuest::start(cfg);
    let client = HostClient::new(default_host_config(guest.addr, &inbox, &state, &keys)).unwrap();
    let first = client.list().unwrap();
    assert!(!first.process_monitoring_configured);
    let task = first
        .tasks
        .iter()
        .find(|t| t.name == "manual.bin")
        .expect("应扫描到 manual.bin");
    assert_eq!(task.state, vmferry::protocol::DownloadState::Verifying);
    assert_eq!(
        task.reason,
        vmferry::protocol::TaskReason::ProcessMonitoringUnconfigured
    );
    std::thread::sleep(Duration::from_millis(1250));
    let later = client.list().unwrap();
    let task = later.tasks.iter().find(|t| t.name == "manual.bin").unwrap();
    assert_eq!(task.state, vmferry::protocol::DownloadState::Verifying);
    let err = client.pull(&task.remote_id, &inbox).unwrap_err();
    assert_eq!(err.code, "not_complete");
    drop(guest);

    // 2) 目录扫描被条目上限截断时，即使目标文件本身已静默超过 settle_secs，也不能完工/拉取。
    let dir2 = test_dir("monitor-scan-truncated");
    let downloads2 = dir2.join("Downloads");
    let inbox2 = dir2.join("inbox");
    let state2 = dir2.join("state");
    for d in [&downloads2, &inbox2, &state2] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(downloads2.join("aaa.bin"), b"pretend-final").unwrap();
    fs::write(downloads2.join("aaa.bin.xltd"), b"").unwrap();
    let mut cfg2 = default_guest_config("127.0.0.1:0", &downloads2, &keys);
    cfg2.process_names = vec!["vmferry-no-such-downloader.exe".into()];
    cfg2.max_scan_entries = 1;
    cfg2.settle_secs = 1;
    cfg2.stall_secs = 4;
    let guest2 = RunningGuest::start(cfg2);
    let client2 =
        HostClient::new(default_host_config(guest2.addr, &inbox2, &state2, &keys)).unwrap();
    let first = client2.list().unwrap();
    assert!(first.scan_truncated, "条目上限应触发 scan_truncated");
    assert!(
        first.tasks.iter().all(|t| t.state != vmferry::protocol::DownloadState::Complete),
        "扫描不完整时不得出现 complete 任务"
    );
    assert!(
        first
            .tasks
            .iter()
            .filter(|t| !t.has_active_marker && t.exists)
            .all(|t| t.reason == vmferry::protocol::TaskReason::ScanIncomplete)
    );
    let task = first.tasks.first().expect("至少扫描到一个任务");
    let err = client2.pull(&task.remote_id, &inbox2).unwrap_err();
    assert_eq!(err.code, "not_complete");
    std::thread::sleep(Duration::from_millis(1250));
    let later = client2.list().unwrap();
    assert!(later.tasks.iter().all(|t| t.state != vmferry::protocol::DownloadState::Complete));
    drop(guest2);
}

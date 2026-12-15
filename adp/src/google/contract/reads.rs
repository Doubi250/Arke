//! Real loopback transfers with deterministic failures and no private credentials.
use super::*;
use parking_lot::Mutex;
use std::{
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, Default)]
enum Fault {
    #[default]
    None,
    Cut(u64),
    Stall(Duration),
    StallIdentity,
    Throttle(Duration),
    Status(u16),
    WrongRange,
    WrongLength,
    Deleted,
    Changed,
    Damage,
}

struct Server {
    stop: Arc<AtomicBool>,
    offsets: Arc<Mutex<Vec<u64>>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn receive(socket: &TcpStream) -> Result<(bool, Option<u64>)> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut r = BufReader::new(socket);
    let mut header = String::new();
    r.read_line(&mut header)?;
    let media = header.contains("alt=media");
    let mut offset = None;
    loop {
        header.clear();
        ensure!(r.read_line(&mut header)? > 0, "request closed");
        if header.trim().is_empty() {
            break;
        }
        if let Some(value) = header.to_lowercase().strip_prefix("range: bytes=") {
            offset = Some(value.split('-').next().unwrap().parse()?);
        }
    }
    Ok((media, offset))
}

fn serve(mut socket: TcpStream, size: u64, start: Option<u64>, fault: Fault) -> Result<()> {
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let offset = start.unwrap_or(0);
    let len = size - offset;
    let code = match fault {
        Fault::Status(code) => code,
        _ if start.is_some() => 206,
        _ => 200,
    };
    let mut count = if let Fault::Cut(n) = fault { n } else { len };
    let range = if code == 206 {
        let at = offset + u64::from(matches!(fault, Fault::WrongRange));
        format!("Content-Range: bytes {at}-{}/{size}\r\n", size - 1)
    } else {
        String::new()
    };
    if code != 206 && code != 200 {
        count = 0
    };
    let length = if count == 0 {
        0
    } else {
        len + u64::from(matches!(fault, Fault::WrongLength))
    };
    write!(
        socket,
        "HTTP/1.1 {code} Test\r\n{range}Content-Length: {length}\r\nConnection: close\r\n\r\n"
    )?;
    let chunk = [if matches!(fault, Fault::Damage) {
        b'y'
    } else {
        b'x'
    }; 65536];
    if let Fault::Stall(idle) = fault {
        thread::sleep(idle);
    }
    while count > 0 {
        let n = count.min(chunk.len() as u64);
        socket.write_all(&chunk[..n as usize])?;
        count -= n;
        if count > 0
            && let Fault::Throttle(delay) = fault
        {
            thread::sleep(delay);
        }
    }
    Ok(())
}

fn setup(size: u64, faults: Vec<Fault>) -> Result<(Rig, Remote, Server)> {
    let mut rig = Rig::authorized(vec![])?;
    rig.google.auth.token("A")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    rig.google.api = format!("http://{}", listener.local_addr()?);
    let object = Remote {
        id: "sample".into(),
        version: "42".into(),
        head_revision_id: "rev1".into(),
        size: Some(size.to_string()),
        sha256_checksum: crate::transfer::hex(&vec![b'x'; size as usize]),
        ..Default::default()
    };
    let mut file = object.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let offsets = Arc::new(Mutex::new(vec![]));
    let server = Server {
        stop: stop.clone(),
        offsets: offsets.clone(),
    };
    thread::spawn(move || -> Result<()> {
        let mut actions = faults.into_iter();
        let mut stall_identity = false;
        while !stop.load(Ordering::Acquire) {
            let mut socket = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            socket.set_nonblocking(false)?;
            let (media, start) = receive(&socket)?;
            if media {
                let fault = actions.next().unwrap_or_default();
                stall_identity = matches!(fault, Fault::StallIdentity);
                offsets.lock().push(start.unwrap_or(0));
                if matches!(fault, Fault::Deleted) {
                    file.trashed = true;
                }
                if matches!(fault, Fault::Changed) {
                    file.head_revision_id = "rev2".into();
                }
                thread::spawn(move || serve(socket, size, start, fault));
            } else {
                if stall_identity {
                    thread::sleep(Duration::from_secs(2));
                }
                let body = serde_json::to_string(&file)?;
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
        }
        Ok(())
    });
    Ok((rig, object, server))
}

fn download(g: &Google, object: &Remote, streaming: bool) -> Result<()> {
    read_sample(g, object, streaming, true)
}
fn read_sample(g: &Google, object: &Remote, streaming: bool, verify: bool) -> Result<()> {
    if streaming {
        let mut node = Node::new("/sample", false);
        node.remote = object.id.clone();
        node.version = object.version_key();
        let mut stream = g.sequential("A", object)?.context("missing slot")?;
        for part in 0..object.size().div_ceil(BLOCK) {
            let data = stream.next(&node, part)?.context("unexpected fallback")?;
            ensure!(
                data.len() as u64 == (object.size() - part * BLOCK).min(BLOCK),
                "wrong size"
            );
        }
    } else {
        let mut tmp = tempfile::tempfile()?;
        g.download_full("A", object, &mut tmp)?;
        ensure!(tmp.metadata()?.len() == object.size(), "short download");
        if verify {
            use std::io::{Seek, SeekFrom};
            tmp.seek(SeekFrom::Start(0))?;
            let mut sample = vec![];
            tmp.read_to_end(&mut sample)?;
            ensure!(
                crate::transfer::hex(&sample) == object.sha256_checksum,
                "direct digest mismatch"
            );
        }
    }
    Ok(())
}

#[test]
fn resumes_interrupted_body_at_contiguous_offset() -> Result<()> {
    for streaming in [false, true] {
        for split in [65536, BLOCK, BLOCK + 157] {
            let (r, obj, s) = setup(BLOCK + 65536, vec![Fault::Cut(split)])?;
            download(&r.google, &obj, streaming)?;
            assert_eq!(*s.offsets.lock(), [0, split]);
            let stats = r.google.download_metrics().unwrap();
            assert_eq!(stats["bytes"], obj.size());
            assert_eq!(stats["resumed_bytes"], obj.size() - split);
            assert_eq!(stats["retries"], 1);
            let checks = if streaming { 2 } else { 1 };
            // The fixture closes each response. Both initial verification and
            // continuation checks must use the independent verifier pool.
            assert_eq!(stats["identity_checks"], checks);
            assert_eq!(stats["identity_connections"], checks);
            assert_eq!(stats["identity_stalls"], 0);
            assert_eq!(stats["connections"], 2 + checks);
            println!("stream={streaming} offset={split} digest=ok {stats}");
        }
    }
    Ok(())
}

#[test]
fn refuses_stale_ranges_and_unbounded_retries() -> Result<()> {
    for fault in [
        Fault::WrongRange,
        Fault::WrongLength,
        Fault::Deleted,
        Fault::Changed,
        Fault::Status(401),
        Fault::Status(404),
        Fault::Status(200),
        Fault::Status(403),
        Fault::Status(416),
        Fault::Status(429),
        Fault::Damage,
    ] {
        for streaming in [false, true] {
            let (r, object, s) = setup(8192, vec![Fault::Cut(4096), fault])?;
            let e = download(&r.google, &object, streaming).unwrap_err();
            println!("stream={streaming} rejected: {e:#}");
            assert_eq!(*s.offsets.lock(), [0, 4096]);
        }
    }
    let (r, object, s) = setup(8192, vec![Fault::Cut(1024); 3])?;
    assert!(download(&r.google, &object, false).is_err());
    assert_eq!(*s.offsets.lock(), [0, 1024, 2048]);
    let (r, mut object, s) = setup(8192, vec![Fault::Cut(1024)])?;
    object.head_revision_id.clear();
    assert!(download(&r.google, &object, false).is_err());
    assert_eq!(*s.offsets.lock(), [0]);
    Ok(())
}
#[test]
fn network_idle_is_not_total_time_or_consumer_pause() -> Result<()> {
    let (mut r, object, s) = setup(65536 * 6, vec![Fault::Throttle(Duration::from_millis(100))])?;
    r.google.reads.idle = Duration::from_millis(400);
    download(&r.google, &object, false)?;
    assert_eq!(*s.offsets.lock(), [0]);
    let (mut r, object, s) = setup(8192, vec![Fault::Stall(Duration::from_secs(2))])?;
    r.google.reads.idle = Duration::from_millis(400);
    download(&r.google, &object, false)?;
    assert_eq!(*s.offsets.lock(), [0, 0]);
    assert_eq!(r.google.download_metrics().unwrap()["stalls"], 1);
    let (mut r, object, s) = setup(8192, vec![])?;
    r.google.reads.idle = Duration::from_millis(300);
    let (mut reader, _tx) = download::Reader::open(&r.google, "A", &object, false)?;
    thread::sleep(Duration::from_millis(450));
    let mut bytes = vec![];
    reader.read_to_end(&mut bytes)?;
    assert_eq!(bytes, vec![b'x'; 8192]);
    assert_eq!(*s.offsets.lock(), [0]);
    Ok(())
}

#[test]
fn stalled_identity_releases_no_unverified_bytes() -> Result<()> {
    let (mut r, object, s) = setup(8192, vec![Fault::StallIdentity])?;
    r.google.reads.idle = Duration::from_millis(400);
    let err = download(&r.google, &object, true).unwrap_err();
    assert!(
        err.to_string().contains("identity check stalled"),
        "{err:#}"
    );
    assert_eq!(*s.offsets.lock(), [0]);
    let stats = r.google.download_metrics().unwrap();
    assert_eq!(stats["identity_checks"], 1);
    assert_eq!(stats["identity_connections"], 1);
    assert_eq!(stats["identity_stalls"], 1);
    assert!(stats["identity_us"].as_u64().unwrap() >= 390_000);
    assert_eq!(stats["bytes"], 0);
    assert_eq!(stats["retries"], 0);
    assert_eq!(stats["stalls"], 0);
    Ok(())
}

#[test]
fn dropping_stalled_readers_returns_all_permits() -> Result<()> {
    let (r, object, _s) = setup(4096, vec![Fault::Stall(Duration::from_secs(3)); 20])?;
    for _ in 0..20 {
        let mut stream = r
            .google
            .sequential("A", &object)?
            .context("leaked permit")?;
        // A seek discards this reader, including its in-flight prefetch.
        assert!(stream.next(&Node::new("/elsewhere", false), 1)?.is_none());
        drop(stream);
        let start = Instant::now();
        loop {
            if let (Some(_one), Some(_two), Some(_three)) = (
                r.google.downloads.stream(),
                r.google.downloads.stream(),
                r.google.downloads.stream(),
            ) {
                break;
            }
            ensure!(start.elapsed() < Duration::from_secs(1), "permit leak");
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(r.google.download_metrics().unwrap()["retries"], 0);
    Ok(())
}

#[test]
#[ignore = "production 30 second idle timer"]
fn real_stalled_download() -> Result<()> {
    let (r, object, s) = setup(65536, vec![Fault::Stall(Duration::from_secs(40))])?;
    let start = Instant::now();
    download(&r.google, &object, true)?;
    println!(
        "stall {:?} {}",
        start.elapsed(),
        r.google.download_metrics().unwrap()
    );
    assert!((30..=35).contains(&start.elapsed().as_secs()));
    assert_eq!(*s.offsets.lock(), [0, 0]);
    Ok(())
}

#[test]
#[ignore = "real-time 20 minute download"]
fn healthy_long_read() -> Result<()> {
    let (r, obj, s) = setup(
        121 * 65536,
        vec![Fault::Throttle(Duration::from_millis(10050))],
    )?;
    let start = Instant::now();
    download(&r.google, &obj, false)?;
    println!(
        "duration={:?} offsets={:?}",
        start.elapsed(),
        s.offsets.lock()
    );
    assert!(start.elapsed() > Duration::from_secs(1200));
    assert_eq!(s.offsets.lock().len(), 1);
    Ok(())
}

#[test]
#[ignore = "repeatable dedicated host I/O benchmark"]
fn read_benchmark() -> Result<()> {
    let (r, obj, s) = setup(128 * MIB, vec![])?;
    let trials = std::env::var("ADP_BENCH_PAIRS").map_or(Ok(20), |s| s.parse::<usize>())?;
    for trial in 0..=trials {
        for stream in [trial % 2 == 0, trial % 2 != 0] {
            let before = r.google.download_metrics().unwrap();
            let start = Instant::now();
            read_sample(&r.google, &obj, stream, false)?;
            let ns = start.elapsed().as_nanos();
            let after = r.google.download_metrics().unwrap();
            let us = after["first_byte_us"].as_u64().unwrap()
                - before["first_byte_us"].as_u64().unwrap();
            let gap = after["last_gap_us"].as_u64().unwrap();
            assert_eq!(after["retries"], 0);
            assert_eq!(
                after["bytes"].as_u64().unwrap() - before["bytes"].as_u64().unwrap(),
                obj.size()
            );
            println!("trial={trial} stream={stream} ns={ns} first_us={us} gap_us={gap}");
        }
    }
    assert_eq!(s.offsets.lock().len(), 2 * (trials + 1));
    Ok(())
}

use super::*;
use std::net::TcpStream;

// The receiver controls the link. A client-side throttle would shrink the
// chunk before it went on the wire and would miss the original failure.
fn request(listener: &TcpListener) -> Result<(BufReader<TcpStream>, String, usize)> {
    let (socket, _) = listener.accept()?;
    socket.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut input = BufReader::new(socket);
    let mut range = String::new();
    let mut size = None;
    loop {
        let mut line = String::new();
        ensure!(input.read_line(&mut line)? > 0, "incomplete HTTP request");
        if line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.trim().split_once(": ") {
            match key.to_ascii_lowercase().as_str() {
                "content-range" => range = value.to_string(),
                "content-length" => size = Some(value.parse()?),
                _ => {}
            }
        }
    }
    Ok((input, range, size.context("missing content length")?))
}
fn setup(size: usize) -> Result<(Rig, TcpListener, std::path::PathBuf, String)> {
    let mut rig = Rig::authorized(vec![])?;
    rig.google.auth.token("A")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    rig.google.media = format!("http://{}", listener.local_addr()?);
    let url = format!("{}/session-private", rig.google.media);
    let path = rig.dir.path().join("slow.bin");
    let block = (0..65536)
        .map(|i| ((i * 17 + 23) % 251) as u8)
        .collect::<Vec<_>>();
    let mut file = File::create(&path)?;
    for i in (0..size).step_by(block.len()) {
        file.write_all(&block[..(size - i).min(block.len())])?;
    }
    drop(file);
    Ok((rig, listener, path, url))
}
fn reply(socket: &mut TcpStream, code: u16, header: &str, body: &str) -> Result<()> {
    write!(
        socket,
        "HTTP/1.1 {code} Fixture\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    socket.flush()?;
    Ok(())
}
#[test]
#[ignore = "real 256-second HTTP receiver, run on the dedicated host"]
fn slow_in_flight_64mib_chunk() -> Result<()> {
    let size = (BLOCK + 64 * MIB) as usize;
    let (rig, listener, path, url) = setup(size)?;
    let expected = Sha256::digest(fs::read(&path)?);
    let receiver = thread::spawn(move || -> Result<_> {
        let mut hash = Sha256::new();
        let (mut input, range, len) = request(&listener)?;
        assert_eq!(range, format!("bytes 0-{}/{size}", BLOCK - 1));
        assert_eq!(len, BLOCK as usize);
        let mut buf = vec![0; len];
        input.read_exact(&mut buf)?;
        reply(input.get_mut(), 308, "Range: bytes=0-8388607\r\n", "")?;
        hash.update(buf);
        let (mut input, range, len) = request(&listener)?;
        assert_eq!(range, format!("bytes {BLOCK}-{}/{size}", size - 1));
        assert_eq!(len, 64 * MIB as usize);
        let mut buf = [0; 64 * 1024];
        let start = Instant::now();
        for i in 1..=1024 {
            input.read_exact(&mut buf)?;
            hash.update(buf);
            thread::sleep(Duration::from_millis(250 * i).saturating_sub(start.elapsed()));
            if i % 128 == 0 {
                println!("receiver={} MiB elapsed={:?}", i / 16, start.elapsed());
            }
        }
        let elapsed = start.elapsed();
        assert!(elapsed.as_secs() > 120);
        reply(
            input.get_mut(),
            200,
            "",
            &DONE.replace("8388621", &size.to_string()),
        )?;
        Ok((elapsed, hash.finalize()))
    });
    let result = rig
        .google
        .resume("A", &url, &path, 0, false, &|_, _| Ok(()))?;
    let (elapsed, digest) = receiver.join().unwrap()?;
    assert_eq!(digest, expected);
    assert_eq!(result.size(), size as u64);
    let sha = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    println!(
        "N1 bytes={size} requests=2 retransmits=0 chunk_seconds={:.3} sha256={sha}",
        elapsed.as_secs_f64()
    );
    rig.requests()?;
    Ok(())
}

#[test]
fn idle_uploads_release_permits_and_resume_from_provider_receipts() -> Result<()> {
    for read_all in [false, true] {
        let size = if read_all { 64 * 1024 } else { BLOCK as usize };
        let (mut rig, listener, path, url) = setup(size)?;
        let idle = Duration::from_millis(700);
        rig.google.payload.send_idle = idle;
        rig.google.payload.response_idle = idle;
        let (tx, rx) = std::sync::mpsc::channel();
        let receiver = thread::spawn(move || -> Result<()> {
            let (mut input, _, len) = request(&listener)?;
            assert_eq!(len, size);
            let mut body = vec![0; size];
            let offset = if read_all { size } else { 256 * 1024 };
            input.read_exact(&mut body[..offset])?;
            rx.recv_timeout(Duration::from_secs(8))?;
            drop(input);
            let (mut probe, range, len) = request(&listener)?;
            assert_eq!(range, format!("bytes */{size}"));
            assert_eq!(len, 0);
            let range = if read_all {
                ""
            } else {
                "Range: bytes=0-262143\r\n"
            };
            reply(probe.get_mut(), 308, range, "")?;
            let (mut retry, range, len) = request(&listener)?;
            let next = if read_all { 0 } else { offset };
            assert_eq!(len, size - next);
            assert_eq!(range, format!("bytes {next}-{}/{size}", size - 1));
            retry.read_exact(&mut body[next..])?;
            reply(
                retry.get_mut(),
                200,
                "",
                &DONE.replace("8388621", &size.to_string()),
            )?;
            Ok(())
        });
        let start = Instant::now();
        let error = rig
            .google
            .resume("A", &url, &path, 0, false, &|_, _| Ok(()))
            .unwrap_err();
        let elapsed = start.elapsed();
        tx.send(())?;
        let phase = if read_all { "response" } else { "send" };
        println!("N2 phase={phase} idle={idle:?} elapsed={elapsed:?}");
        assert!(
            error
                .to_string()
                .contains(&format!("upload {phase} stalled")),
            "{error}"
        );
        assert!(!format!("{error:#}").contains("session-private"));
        assert!(elapsed >= idle && elapsed < idle + Duration::from_secs(2));
        let result = rig
            .google
            .resume("A", &url, &path, 0, true, &|_, _| Ok(()))?;
        assert_eq!(result.size(), size as u64);
        receiver.join().unwrap()?;
        rig.requests()?;
    }
    Ok(())
}

#[test]
fn disconnect_and_probe_no_range_and_404() -> Result<()> {
    let (rig, listener, path, url) = setup(512 * 1024)?;
    let server = thread::spawn(move || -> Result<()> {
        let (mut input, _, _) = request(&listener)?;
        let mut body = vec![0; 65536];
        input.read_exact(&mut body)?;
        drop(input);
        let (mut probe, range, len) = request(&listener)?;
        assert_eq!(range, "bytes */524288");
        assert_eq!(len, 0);
        reply(probe.get_mut(), 308, "", "")?;
        let (mut retry, range, len) = request(&listener)?;
        assert_eq!(range, "bytes 0-524287/524288");
        assert_eq!(len, 524288);
        retry.read_exact(&mut vec![0; len])?;
        reply(retry.get_mut(), 404, "", "")
    });
    let first = rig
        .google
        .resume("A", &url, &path, 0, false, &|_, _| Ok(()))
        .unwrap_err();
    assert!(!format!("{first:#}").contains("session-private"));
    let reset = std::sync::atomic::AtomicBool::default();
    let retry = rig.google.resume("A", &url, &path, 0, true, &|s, at| {
        reset.store(
            s.is_empty() && at == 0,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(())
    });
    assert!(
        retry
            .unwrap_err()
            .to_string()
            .contains("session no longer available")
    );
    assert!(reset.into_inner());
    server.join().unwrap()?;
    rig.requests()?;
    Ok(())
}

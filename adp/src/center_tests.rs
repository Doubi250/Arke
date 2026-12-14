use super::*;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

fn call(p: &Engine, method: &str, mut args: Value) -> Result<Value> {
    args["pool"] = json!(p.config().pool);
    p.dispatch(method, &args, &AtomicBool::new(false))
}
fn pause(p: &Engine, paused: bool) -> Result<Value> {
    call(
        p,
        "transfer.control",
        json!({"revision":p.traffic.policy().revision,"paused":paused}),
    )
}
fn limit(p: &Engine, up: u64, down: u64) -> Result<Value> {
    call(
        p,
        "settings.apply",
        json!({"revision":p.traffic.policy().revision,"transfer":{"up_bps":up,"down_bps":down}}),
    )
}
fn seed(p: &Engine, start: usize, end: usize) -> Result<()> {
    let c = p.db.lock();
    let tx = c.unchecked_transaction()?;
    for i in start..=end {
        let mut n = Node::new(&format!("/合并/文件-{i:05}.txt"), false);
        n.id = format!("node-{i:05}");
        n.account = if i % 2 == 0 { "A" } else { "B" }.into();
        n.mark(if i == 101 || i == 882 {
            "conflict"
        } else {
            "dirty"
        });
        db::save(&tx, &n)?;
    }
    tx.commit()?;
    Ok(())
}

#[test]
fn full_queue_legacy_filter_pages_and_stable_anchor() -> Result<()> {
    let (_dir, _d, p) = lab(2)?;
    seed(&p, 1, 882)?;
    assert_eq!(
        call(&p, "transfer.list", json!({"limit":100}))?
            .as_array()
            .unwrap()
            .len(),
        100
    );
    let mut request = json!({"limit":100});
    let mut ids = HashSet::new();
    let mut cursor = Value::Null;
    loop {
        let res = call(&p, "transfer.page", request.clone())?;
        assert_eq!(res["total"], 882);
        for item in res["items"].as_array().unwrap() {
            assert!(ids.insert(item["id"].clone()));
        }
        if res["next"].is_null() {
            break;
        }
        cursor = res["next"].clone();
        request["cursor"] = cursor.clone();
    }
    assert_eq!(ids.len(), 882);
    for (q, count) in [("文件-00101", 1), ("00882.TXT", 1), ("合并", 882)] {
        let result = call(&p, "transfer.page", json!({"query":q,"view":"grouped"}))?;
        assert_eq!(result["total"], count);
    }
    let result = call(
        &p,
        "transfer.page",
        json!({"status":"conflict","account":"B"}),
    )?;
    assert_eq!(result["total"], 1);
    assert_eq!(result["items"][0]["id"], "node-00101");
    let before = p.transfer_summary()?;
    assert_eq!(before["pending"], 882);
    assert_eq!(before["conflicts"], 2);
    seed(&p, 883, 900)?;
    let result = call(
        &p,
        "transfer.page",
        json!({"cursor":cursor,"anchor":"upload:node-00101:1"}),
    )?;
    assert_eq!(result["reset"], true);
    assert_eq!(result["offset"], 100);
    Ok(())
}

#[test]
fn policy_preview_conflict_hot_change_and_restart_preserve_local_writes() -> Result<()> {
    let (dir, d, p) = members(2)?;
    let cfg = (*p.config()).clone();
    let policy = json!({"revision":0,"paused":false,"up_bps":0,"down_bps":0});
    assert_eq!(p.summary()?["transfer_policy"], policy);
    let preview = call(
        &p,
        "settings.preview",
        json!({"revision":0,"transfer":{"up_bps":65536}}),
    )?;
    assert_eq!(preview["remount"], false);
    assert_eq!(p.summary()?["transfer_policy"], policy);
    limit(&p, 65536, 5000000)?;
    assert!(call(&p, "transfer.control", json!({"revision":0,"paused":true})).is_err());
    pause(&p, true)?;
    assert_eq!(
        call(&p, "transfer.control", json!({"revision":1,"paused":true}))?["policy"]["revision"],
        2
    );
    for patch in [
        json!({"up_bps":-1}),
        json!({"up_bps":1.5}),
        json!({"paused":true}),
    ] {
        assert!(call(&p, "settings.apply", json!({"revision":2,"transfer":patch})).is_err());
    }
    let n = p.create("/deferred", false)?;
    p.write(&n.id, 0, b"save me", false, false)?;
    p.flush_windows(&n.id)?;
    assert!(!p.sync_next()?);
    assert_eq!(p.get(&n.id)?.state, "dirty");
    drop(p);
    let p = Engine::open(dir.path(), cfg, d)?;
    assert!(p.background_paused());
    assert_eq!(p.traffic.policy().down_bps, 5000000);
    assert_eq!(p.traffic.policy().up_bps, 65536);
    assert!(!p.sync_next()?);
    assert_eq!(fs::read(p.dirty(&n.id))?, b"save me");
    pause(&p, false)?;
    assert!(p.sync_next()?);
    assert_eq!(p.get(&n.id)?.state, "clean");
    Ok(())
}

#[test]
fn grouped_120_retries_only_failed_members_and_keeps_external_separate() -> Result<()> {
    let (_tmp, _d, p) = lab(2)?;
    seed(&p, 1, 121)?;
    let paths = (1..=120)
        .map(|i| format!("/合并/文件-{i:05}.txt"))
        .collect::<Vec<_>>();
    let args = json!({"paths":paths,"operation":"copy-120"});
    let response = call(&p, "transfer.attach", args.clone())?;
    assert_eq!(response["accepted"], 120);
    assert_eq!(call(&p, "transfer.attach", args)?, response);
    assert_eq!(
        call(&p, "transfer.result", json!({"operation":"copy-120"}))?,
        response
    );
    {
        let db = p.db.lock();
        let tx = db.unchecked_transaction()?;
        for i in 1..=120 {
            let mut n = db::node(&tx, &format!("node-{i:05}"))?;
            if i == 4 || i == 110 {
                db::record(&tx, &n.id, "failed", r#"{"op":"dirty"}"#)?;
                db::set_error(&tx, &n.id, "retry", "simulated")?;
            } else {
                n.state = "clean".into();
                db::save(&tx, &n)?;
            }
        }
        tx.commit()?;
    }
    assert_eq!(
        call(&p, "transfer.page", json!({"view":"grouped"}))?["total"],
        2
    );
    p.prune_batches()?;
    let rows = call(&p, "transfer.page", json!({"view":"grouped"}))?;
    assert_eq!(rows["total"], 2);
    let group = &rows["items"][0];
    assert_eq!(group["total"], 120);
    assert_eq!(group["completed"], 118);
    assert_eq!(group["failed"], 2);
    assert_eq!(rows["items"][1]["id"], "node-00121");
    let partial = call(
        &p,
        "transfer.page",
        json!({"view":"grouped","status":"failed","account":"A"}),
    )?;
    assert_eq!(partial["items"][0]["matched"], 2);
    let flat = call(
        &p,
        "transfer.page",
        json!({"batch":"copy-120","status":"failed"}),
    )?;
    assert_eq!(flat["total"], 2);
    let issues = call(&p, "transfer.issues", json!({}))?;
    assert_eq!(issues["total"], 2);
    let viewed = issues["items"][0]["issue"].clone();
    call(&p, "transfer.seen", json!({"issues":[viewed]}))?;
    assert_eq!(p.transfer_summary()?["unseen"], 1);
    let retry = json!({"batch":"copy-120","operation":"retry-120"});
    let accepted = call(&p, "transfer.retryItems", retry.clone())?;
    assert_eq!(accepted["accepted"], 2);
    assert_eq!(call(&p, "transfer.retryItems", retry)?, accepted);
    assert_eq!(
        call(&p, "transfer.page", json!({"batch":"copy-120"}))?["total"],
        120
    );
    assert_eq!(p.transfer_summary()?["failed"], 0);
    db::set_error(&p.db.lock(), "node-00004", "retry", "again")?;
    assert_eq!(p.transfer_summary()?["unseen"], 0);
    let mut n = p.get("node-00004")?;
    n.mark("dirty");
    db::save(&p.db.lock(), &n)?;
    db::set_error(&p.db.lock(), &n.id, "retry", "new version")?;
    assert_eq!(p.transfer_summary()?["unseen"], 1);
    let stale = call(
        &p,
        "transfer.retryItems",
        json!({"operation":"old","items":flat["items"]}),
    )?;
    assert_eq!(stale["accepted"], 0);
    assert_eq!(stale["skipped"], 2);
    Ok(())
}

#[test]
fn manual_pin_survives_pause_disconnect_restart_failed_item_and_cancel() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let parent = p.create("/Photos", true)?;
    p.process(&parent.id)?;
    let a = put(&p, "/Photos/first.bin", b"first")?;
    let b = put(&p, "/Photos/last.bin", b"second")?;
    p.release(&parent.id)?;
    pause(&p, true)?;
    limit(&p, 1, 1)?;
    p.online.store(false, Ordering::Relaxed);
    let ack = call(
        &p,
        "pin.enqueue",
        json!({"operation":"photos","paths":["/Photos",&a.path]}),
    )?;
    assert_eq!(ack["accepted"], 2);
    let before = p.cache_stats()?;
    assert_eq!(before["pending_pins"], 11);
    assert_eq!(
        before["local_writable"],
        before["free"].as_u64().unwrap() - 11
    );
    let folder = p.info(&p.get(&parent.id)?)?;
    assert_eq!(folder["offline_ready"], false);
    assert_eq!(folder["offline_files"], 0);
    assert_eq!(folder["offline_total"], 2);
    assert!(
        p.search("offline:", 100, &AtomicBool::new(false))?
            .is_empty()
    );
    assert!(!p.pin_next()?);
    assert_eq!(p.transfer_summary()?["pins"], 2);
    let cfg = (*p.config()).clone();
    drop(p);
    let p = Engine::open(tmp.path(), cfg, d.clone())?;
    assert!(p.pin_next()?);
    d.fault("A", "remote: offline")?;
    assert!(p.pin_next()?);
    let summary = p.transfer_summary()?;
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["background"]["down_bytes"], 0);
    let rows = call(&p, "transfer.page", json!({"view":"grouped"}))?;
    assert_eq!(rows["items"][0]["completed"], 1);
    d.fault("A", "")?;
    call(
        &p,
        "transfer.retryItems",
        json!({"operation":"photos-retry","batch":"photos"}),
    )?;
    assert!(p.pin_next()?);
    assert_eq!(
        call(&p, "transfer.page", json!({"view":"grouped"}))?["total"],
        0
    );
    p.prune_batches()?;
    let summary = p.transfer_summary()?;
    assert_eq!(summary["pending"], 0);
    assert_eq!(summary["manual"]["down_bytes"], 11);
    let after = p.cache_stats()?;
    assert_eq!(after["pending_pins"], 0);
    assert_eq!(after["pinned"], 11);
    assert_eq!(after["local_writable"], after["free"]);
    assert_eq!(p.info(&p.get(&parent.id)?)?["offline_ready"], true);
    assert_eq!(p.search("offline:", 100, &AtomicBool::new(false))?.len(), 3);
    assert_eq!(p.cache_bytes(&a)?, a.size);
    assert_eq!(p.cache_bytes(&b)?, b.size);
    p.release(&parent.id)?;
    call(
        &p,
        "pin.enqueue",
        json!({"operation":"cancel","paths":["/Photos"]}),
    )?;
    p.pin(&parent.id, false)?;
    assert!(!p.pin_next()?);
    assert_eq!(p.transfer_summary()?["pending"], 0);
    Ok(())
}

#[test]
fn explicit_import_tracks_one_task_without_a_redundant_group() -> Result<()> {
    let (tmp, _d, p) = lab(2)?;
    let path = tmp.path().join("source.txt");
    std::fs::write(&path, b"import from disk")?;
    let n = p.import(&path, "/file.txt")?;
    let row = call(&p, "transfer.page", json!({"view":"grouped"}))?;
    assert_eq!(row["total"], 1);
    let item = &row["items"][0];
    assert_eq!(item["id"], n.id);
    assert!(item["batch"].as_str().is_some_and(|b| !b.is_empty()));
    p.process(&n.id)?;
    assert_eq!(call(&p, "transfer.page", json!({}))?["total"], 0);
    Ok(())
}

#[test]
fn lost_pin_block_reopens_only_missing_bytes_and_does_not_advertise_ready() -> Result<()> {
    let (dir, d, p) = members(2)?;
    let n = put(&p, "/recover.bin", b"cached")?;
    // Drop the whole-file optimization: exercise the legacy block layout.
    p.release(&n.id)?;
    p.pin(&n.id, true)?;
    let cfg = (*p.config()).clone();
    let block = p.cache_file(&p.get(&n.id)?, 0);
    drop(p);
    fs::remove_file(block)?;
    let p = Engine::open(dir.path(), cfg, d)?;
    let n = p.get(&n.id)?;
    assert_eq!(p.info(&n)?["offline_ready"], false);
    assert_eq!(p.transfer_summary()?["refill"], 1);
    p.refresh_pins(&n.account)?;
    assert_eq!(p.info(&n)?["offline_ready"], true);
    Ok(())
}

#[test]
fn copy_registration_rejects_unrelated_overwritten_and_late_destinations() -> Result<()> {
    let (_dir, _d, p) = members(2)?;
    let begin = json!({"operation":"shell","pid":123,"root":"/"});
    call(&p, "transfer.begin", begin.clone())?;
    let mut paths = vec![];
    for (i, pid) in [(0, 123), (1, 123), (2, 400)] {
        let n = p.create(&format!("/report ({i}).txt"), false)?;
        p.close_writer(&n.id, Some(pid))?;
        if i == 1 {
            p.write(&n.id, 0, b"new data", false, false)?;
        }
        paths.push(n.path);
    }
    let mut request = json!({"batch":"shell","operation":"shell-1","paths":paths});
    let reply = call(&p, "transfer.attach", request.clone())?;
    assert_eq!(reply["accepted"], 1);
    assert_eq!(reply["skipped"], 2);
    call(&p, "transfer.finish", begin)?;
    assert_eq!(call(&p, "transfer.attach", request.clone())?, reply);
    request["operation"] = json!("shell-2");
    assert!(call(&p, "transfer.attach", request).is_err());
    Ok(())
}

fn wait_active(p: &Engine) -> Result<()> {
    let start = Instant::now();
    while p.traffic.summary()["background"]["active"] == 0 {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "worker never claimed file"
        );
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn interrupt_low_rate_then_promote_explicit_flush_without_duplicate_upload() -> Result<()> {
    let (_dir, _d, p) = members(2)?;
    call(
        &p,
        "settings.apply",
        json!({"patch":{"write_mode":"cloud"}}),
    )?;
    limit(&p, 1, 1)?;
    let n = p.create("/flush-hot.bin", false)?;
    p.write(&n.id, 0, &vec![7; 131072], false, false)?;
    let run = || {
        let p = p.clone();
        thread::spawn(move || p.sync_next())
    };
    let worker = run();
    wait_active(&p)?;
    pause(&p, true)?;
    assert!(!worker.join().unwrap()?);
    assert_eq!(p.get(&n.id)?.state, "dirty");
    assert_eq!(p.transfer_summary()?["failed"], 0);
    pause(&p, false)?;
    let worker = run();
    wait_active(&p)?;
    p.flush_windows(&n.id)?;
    worker.join().unwrap()?;
    assert_eq!(p.get(&n.id)?.state, "clean");
    assert_eq!(p.traffic.summary()["foreground"]["up_bytes"], 131072);
    assert_eq!(p.traffic.summary()["background"]["up_bytes"], 0);
    pause(&p, true)?;
    let next = p.create("/flush-paused.bin", false)?;
    p.write(&next.id, 0, b"live", false, false)?;
    p.flush_windows(&next.id)?;
    assert_eq!(p.get(&next.id)?.state, "clean");
    assert!(p.background_paused());
    Ok(())
}

#[test]
fn concurrent_readers_share_throttled_download_and_cache_hits_are_zero() -> Result<()> {
    let (_dir, _d, p) = members(2)?;
    let n = put(&p, "/video", &vec![37; 131072])?;
    p.release(&n.id)?;
    let mut pinned = p.get(&n.id)?;
    pinned.pinned = true;
    db::save(&p.db.lock(), &pinned)?;
    limit(&p, 1, 1)?;
    assert_eq!(p.transfer_summary()?["refill"], 1);
    let other = p.clone();
    let fill = thread::spawn(move || other.refresh_pins("A"));
    wait_active(&p)?;
    thread::sleep(Duration::from_millis(50));
    thread::scope(|s| -> Result<()> {
        let read = || -> Result<()> {
            let mut bytes = [0; 10];
            p.read(&n.id, 0, &mut bytes)?;
            assert_eq!(bytes, [37; 10]);
            Ok(())
        };
        let a = s.spawn(read);
        let b = s.spawn(read);
        a.join().unwrap()?;
        b.join().unwrap()?;
        Ok(())
    })?;
    fill.join().unwrap()?;
    let summary = p.transfer_summary()?;
    assert_eq!(summary["foreground"]["down_bytes"], 131072);
    assert_eq!(summary["background"]["down_bytes"], 0);
    assert_eq!(summary["pending"], 0);
    assert_eq!(call(&p, "activity.page", json!({}))?["total"], 1);
    p.read(&n.id, 0, &mut [0; 8])?;
    assert_eq!(p.transfer_summary()?["foreground"]["down_bytes"], 131072);
    Ok(())
}

#[test]
#[ignore = "30-round release performance measurement"]
fn queue_10000_benchmark() -> Result<()> {
    let (_dir, _d, p) = lab(4)?;
    seed(&p, 1, 10000)?;
    for method in ["transfer.summary", "transfer.page"] {
        let mut ms = vec![];
        for i in 0..31 {
            let start = Instant::now();
            let page = call(
                &p,
                method,
                json!({"query":"文件-0","view":if i%2==0{"grouped"}else{"flat"}}),
            )?;
            if method == "transfer.page" {
                assert_eq!(page["total"], 9999);
            }
            if i > 0 {
                ms.push(start.elapsed().as_micros());
            }
        }
        ms.sort();
        println!(
            "{method} 10000 tasks μs p50={} p95={} max={}",
            ms[14], ms[28], ms[29]
        );
    }
    Ok(())
}

// Independent TCP endpoints count actual payload. Commands and receipts are
// deliberately not part of either counter. All streams use the real limiter.
#[test]
#[ignore = "30 paired TCP transfers for each exempt lane"]
fn loopback_exempt_traffic() -> Result<()> {
    use crate::traffic::{self, Lane};
    use std::{
        io::Read,
        net::{TcpListener, TcpStream},
    };
    // The peer's clock, independent of the pool, supplies a 32 MiB/s link.
    fn receive(p: &Engine, lane: Lane) -> Result<f64> {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(server.local_addr()?)?;
        let (mut peer, _) = server.accept()?;
        let n = Node::new("/cold", false);
        let data = [9u8; 65536];
        let sending = thread::spawn(move || -> Result<()> {
            let mut start = [0];
            peer.read_exact(&mut start)?;
            let now = Instant::now();
            for i in 1..=64 {
                thread::sleep(Duration::from_micros(1953 * i).saturating_sub(now.elapsed()));
                peer.write_all(&data)?;
            }
            Ok(())
        });
        let before = p.traffic.summary()[lane.name()]["down_bytes"]
            .as_u64()
            .unwrap();
        let began = Instant::now();
        let result = p.traffic.run(lane, &n, || {
            client.write_all(&[1])?;
            let mut reader = traffic::measured(&mut client, false);
            traffic::ranges(0, 4 * 1024 * 1024, |_, len| {
                let mut buf = vec![0; len as usize];
                reader.read_exact(&mut buf)?;
                Ok(buf)
            })
        })?;
        let seconds = began.elapsed().as_secs_f64();
        sending.join().unwrap()?;
        assert!(result.iter().all(|&v| v == 9));
        assert_eq!(
            p.traffic.summary()[lane.name()]["down_bytes"],
            before + result.len() as u64
        );
        Ok(seconds)
    }
    let (_dir, _provider, p) = lab(4)?;
    for lane in [Lane::Foreground, Lane::Manual] {
        let mut ratios = Vec::new();
        for i in 0..=30 {
            let mut seconds = [0.; 2];
            for limited in [i % 2 == 0, i % 2 != 0] {
                let rate = if limited { 65536 } else { 0 };
                limit(&p, rate, rate)?;
                pause(&p, limited)?;
                seconds[limited as usize] = receive(&p, lane)?;
            }
            if i > 0 {
                ratios.push(seconds[0] / seconds[1]);
            }
        }
        ratios.sort_by(f64::total_cmp);
        let median = (ratios[14] + ratios[15]) / 2.;
        println!(
            "{} paired throughput, n=30, median {:.2}%, min {:.2}%, max {:.2}%",
            lane.name(),
            median * 100.,
            ratios[0] * 100.,
            ratios[29] * 100.
        );
        ensure!(
            median >= 0.9,
            "exempt transfer affected by background policy"
        );
    }
    assert_eq!(p.traffic.summary()["background"]["down_bytes"], 0);
    Ok(())
}

#[test]
#[ignore = "four simultaneous 60-second TCP bandwidth measurements"]
fn loopback_rate_accuracy() -> Result<()> {
    use crate::traffic::{self, Lane, Parked};
    use std::{
        io::Read,
        net::{TcpListener, TcpStream},
        sync::atomic::AtomicU64,
    };
    fn run(accounts: usize, rate: u64) -> Result<()> {
        let (_dir, _d, p) = lab(accounts)?;
        limit(&p, rate, rate)?;
        let tally = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let mut jobs = vec![];
        for up in [true, false] {
            for i in 0..accounts {
                let p = p.clone();
                let counter = tally.clone();
                jobs.push(thread::spawn(move || -> Result<()> {
                    let listener = TcpListener::bind("127.0.0.1:0")?;
                    let mut client = TcpStream::connect(listener.local_addr()?)?;
                    let (mut peer, _) = listener.accept()?;
                    let mut n = Node::new(&format!("/flow-{i}-{up}"), false);
                    n.account = ((b'A' + i as u8) as char).to_string();
                    let count = if up { 262144 } else { 65536 };
                    let data = vec![1u8; count];
                    let mut out = vec![0u8; count];
                    let endpoint = thread::spawn(move || -> Result<()> {
                        let mut buf = vec![0; count];
                        loop {
                            if up {
                                let len = peer.read(&mut buf)?;
                                if len == 0 {
                                    break;
                                }
                                counter[1].fetch_add(len as u64, Ordering::Relaxed);
                            } else {
                                if peer.read(&mut buf[..1])? == 0 {
                                    break;
                                }
                                peer.write_all(&buf)?;
                                counter[0].fetch_add(count as u64, Ordering::Relaxed);
                            }
                        }
                        Ok(())
                    });
                    let result = p.traffic.run(Lane::Background, &n, || -> Result<()> {
                        loop {
                            traffic::charge(up, count as u64)?;
                            if up {
                                std::io::copy(
                                    &mut traffic::measured(data.as_slice(), true),
                                    &mut client,
                                )?;
                            } else {
                                client.write_all(&[1])?;
                                traffic::measured(&mut client, false).read_exact(&mut out)?;
                            }
                        }
                    });
                    drop(client);
                    endpoint.join().unwrap()?;
                    assert!(result.unwrap_err().is::<Parked>());
                    Ok(())
                }));
            }
        }
        let capture = || {
            let summary = p.traffic.summary();
            [0, 1].map(|i| {
                (
                    tally[i].load(Ordering::Relaxed),
                    summary["background"][["down_bytes", "up_bytes"][i]]
                        .as_u64()
                        .unwrap(),
                )
            })
        };
        thread::sleep(Duration::from_millis(5350));
        let start = Instant::now();
        let before = capture();
        thread::sleep(Duration::from_secs(60));
        let after = capture();
        let elapsed = start.elapsed().as_secs_f64();
        pause(&p, true)?;
        for worker in jobs {
            worker.join().unwrap()?;
        }
        for i in 0..2 {
            let server = (after[i].0 - before[i].0) as f64;
            let meter = (after[i].1 - before[i].1) as f64;
            let actual = server / elapsed;
            let error = (meter / server - 1.).abs();
            println!(
                "{accounts} accounts, {rate} B/s, {} observed {actual:.0} B/s, meter error {:.3}%",
                ["down", "up"][i],
                error * 100.
            );
            ensure!(
                (0.90..=1.05).contains(&(actual / rate as f64)) && error <= 0.05,
                "outside transfer limits"
            );
        }
        Ok(())
    }
    thread::scope(|s| {
        let cases = [(2, 65536), (4, 65536), (2, 5000000), (4, 5000000)];
        let workers = cases.map(|(count, rate)| s.spawn(move || run(count, rate)));
        for worker in workers {
            worker.join().unwrap()?;
        }
        Ok(())
    })
}

#[test]
fn directory_reuses_only_current_children_and_dot_entries() -> Result<()> {
    let (_dir, _drive, p) = lab(2)?;
    let above = p.create("/above", true)?;
    let here = p.create("/above/here", true)?;
    let file = p.create("/above/here/item", false)?;
    let first = p.directory(&here)?;
    assert!(first.formatted.is_some());
    p.basic(&above.id, 2, 0, 0)?;
    let changed = p.directory(&here)?;
    assert_eq!(changed.dots.as_ref().unwrap()[1].attr, 2);
    assert!(!Arc::ptr_eq(&first, &changed));
    p.basic(&here.id, 4, 0, 0)?;
    let changed = p.directory(&here)?;
    assert_eq!(changed.dots.as_ref().unwrap()[0].attr, 4);
    p.pin(&file.id, true)?;
    assert!(p.directory(&here)?.formatted.is_none());
    p.pin(&file.id, false)?;
    assert!(p.directory(&here)?.formatted.is_some());
    assert!(p.directory(&p.stat("/")?)?.dots.is_none());
    Ok(())
}

#[test]
fn directory_watch_follows_commit_rollback_removal_and_moves() -> Result<()> {
    let (_dir, _drive, p) = lab(2)?;
    let left = p.create("/left", true)?;
    let right = p.create("/right", true)?;
    let file = p.create("/left/a", false)?;
    let before = p.directory(&left)?;
    assert_eq!(before[0].name(), "a");
    {
        let c = p.db.lock();
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM nodes WHERE id=?", [&file.id])?;
        tx.rollback()?;
    }
    assert!(Arc::ptr_eq(&before, &p.directory(&left)?));
    p.write(&file.id, 0, b"contents", false, false)?;
    assert_eq!(p.directory(&left)?[0].size, 8);
    p.rename(&file.id, "/right/new", false)?;
    assert!(p.directory(&left)?.is_empty());
    assert_eq!(p.directory(&right)?[0].name(), "new");
    p.rename(&file.id, "/left/a", false)?;
    let empty = p.directory(&right)?;
    assert!(empty.is_empty());
    p.rename(&file.id, "/right/b", false)?;
    assert_eq!(p.directory(&right)?.len(), 1);
    p.delete(&file.id)?;
    assert!(p.directory(&right)?.is_empty());
    assert_eq!(before[0].name(), "a");
    Ok(())
}

#[test]
#[ignore = "mixed 10K directory/queue contention, run in release"]
fn mixed_directory_and_queue_benchmark() -> Result<()> {
    for accounts in [2, 4] {
        let (dir, drive, p) = lab(accounts)?;
        call(&p, "lab.fixture", json!({}))?;
        seed(&p, 1, 10000)?;
        let dir_node = p.stat("/bench-10000")?;
        let root = p.directory(&dir_node)?;
        assert_eq!(root.len(), 10000);
        let reference = p.list(&dir_node.path)?;
        assert!(
            reference
                .iter()
                .zip(root.iter())
                .all(|(a, b)| a.id == b.id && a.name() == b.name() && a.size == b.size)
        );
        let mut sync = Node::new("/other/sync", false);
        sync.remote = "fixture".into();
        db::save(&p.db.lock(), &sync)?;
        p.db.lock().execute("INSERT INTO uploads(node,account,bytes,remote,generation) VALUES('node-00001','B',0,'fixture',0)",[])?;
        let args = json!({"query":"文件-001","view":"flat","limit":10});
        let expected = p.transfer_page(&args)?;
        assert_eq!(expected["total"], 100);
        let cancel = AtomicBool::default();
        assert_eq!(p.search("file-09999", 5, &cancel)?.len(), 1);
        let start = Instant::now();
        p.db.trace.start();
        let worker = p.clone();
        let writer = thread::spawn(move || -> Result<()> {
            for n in 0..1000i64 {
                sync.size = n as u64;
                sync.account = ((b'A' + (n as usize % accounts) as u8) as char).to_string();
                {
                    let c = worker.db.at("sync");
                    let tx = c.unchecked_transaction()?;
                    {
                        let _timer = worker.db.trace.time("sync", "sql");
                        db::save(&tx, &sync)?;
                        tx.execute("UPDATE uploads SET done=? WHERE node='node-00001'", [n])?;
                        tx.execute(
                            "INSERT OR REPLACE INTO blocks VALUES(?,'fixture',0,?,?)",
                            rusqlite::params![sync.id, n, now()],
                        )?;
                    }
                    let _timer = worker.db.trace.time("sync", "commit");
                    if n % 7 == 0 {
                        tx.rollback()?;
                    } else {
                        tx.commit()?;
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        });
        for i in 0..1000 {
            assert_eq!(p.directory(&dir_node)?.len(), 10000);
            assert_eq!(p.get(&root[i].id)?.name(), root[i].name());
            if i % 10 == 0 {
                let mut query = args.clone();
                if i % 20 == 0 {
                    query["view"] = json!("grouped");
                }
                let page = p.transfer_page(&query)?;
                assert_eq!(page["total"], expected["total"]);
                assert_eq!(page["items"], expected["items"]);
                cancel.store(i % 50 == 0, Ordering::Relaxed);
                let hits = p.search("file-09999", 5, &cancel)?;
                assert_eq!(hits.len(), usize::from(i % 50 != 0));
            }
        }
        writer.join().unwrap()?;
        let mut data = p.db.trace.finish();
        data["accounts"] = json!(accounts);
        data["seconds"] = json!(start.elapsed().as_secs_f64());
        println!("ADP_DB {data}");
        let cfg = (*p.config()).clone();
        drop(p);
        let p = Engine::open(dir.path(), cfg, drive)?;
        assert_eq!(p.stat("/other/sync")?.size, 999);
        let c = p.db.lock();
        assert_eq!(
            c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        assert_eq!(
            c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
            2
        );
    }
    Ok(())
}

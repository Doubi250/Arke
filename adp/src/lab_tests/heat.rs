//! Same trace runs against the archived baseline and this candidate.
use super::*;
use std::time::{Duration, Instant};

#[test]
#[ignore = "uses three real 30-second frequency windows"]
fn hot_revisit_trace() -> Result<()> {
    let (_root, _, p) = members(2)?;
    const SIZE: usize = 1024 * 1024;
    let mut nodes = vec![];
    for i in 0..32 {
        let n = put(&p, &format!("/trace-{i}"), &vec![i as u8; SIZE])?;
        p.release(&n.id)?;
        nodes.push(n);
    }
    Arc::make_mut(&mut p.cfg.write()).cache_max = 20 * SIZE as u64;
    let bytes = || p.metrics.snapshot()["download"]["bytes"].as_u64().unwrap();
    let mut buf = vec![0; SIZE];
    let mut read = |i: usize| -> Result<()> {
        assert_eq!(p.read(&nodes[i].id, 0, &mut buf)?, SIZE);
        assert_eq!(buf[SIZE - 1], i as u8);
        Ok(())
    };
    let begin = bytes();
    for window in 0..3 {
        if window > 0 {
            std::thread::sleep(Duration::from_millis(30100));
        }
        for i in 0..4 {
            read(i)?;
        }
    }
    // Exercise a hot read loop separately. Its extra reads are excluded
    // from the trace's byte hit ratio.
    let mut latencies = Vec::new();
    let hot = Instant::now();
    for i in 0..2048 {
        let t = Instant::now();
        read(i % 4)?;
        latencies.push(t.elapsed().as_nanos());
    }
    let nanos = hot.elapsed().as_nanos();
    latencies.sort_unstable();
    for i in 4..32 {
        read(i)?;
        p.evict(0)?;
    }
    let before = bytes();
    for i in 0..4 {
        read(i)?;
        p.evict(0)?;
    }
    let downloaded = bytes() - begin;
    let used =
        p.db.lock()
            .query_row("SELECT sum(bytes) FROM blocks", [], |r| r.get::<_, i64>(0))? as u64;
    assert!(used <= 20 * SIZE as u64);
    println!(
        "TRACE {}",
        serde_json::json!({"capacity":20*SIZE,"used":used,"revisit":bytes()-before,"downloaded":downloaded,"trace_bytes":44*SIZE,"hot_mib_s":2048e9/nanos as f64,"hot_p95_us":latencies[1945]/1000})
    );
    Ok(())
}

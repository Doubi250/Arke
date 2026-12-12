//! User-session pipe: one versioned, length-delimited JSON request per connection.
use crate::{
    engine::{Engine, persist},
    model::*,
    security,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
const MAX: u32 = 16 * 1024 * 1024;

fn endpoint(home: &Path) -> Result<String> {
    let data: Value = serde_json::from_slice(
        &fs::read(home.join("runtime.json")).context("ADP is not running; use adp mount")?,
    )?;
    let pipe = data["pipe"].as_str().context("missing endpoint")?;
    ensure!(
        pipe.strip_prefix(r"\\.\pipe\arke-adp-")
            .is_some_and(|v| uuid::Uuid::parse_str(v).is_ok()),
        "invalid ADP endpoint"
    );
    Ok(pipe.into())
}
pub fn call(home: &Path, method: &str, args: &Value) -> Result<Value> {
    let pipe = endpoint(home)?;
    let mut channel = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(0x10000)
        .open(&pipe)?;
    let id = uuid();
    let request = serde_json::to_vec(&json!({"v":1,"method":method,"id":id,"params":args}))?;
    ensure!(request.len() <= MAX as usize, "request too large");
    channel.write_all(&(request.len() as u32).to_le_bytes())?;
    channel.write_all(&request)?;
    let mut length = [0; 4];
    channel.read_exact(&mut length)?;
    let len = u32::from_le_bytes(length);
    ensure!(len <= MAX, "reply too large");
    let mut buf = vec![0; len as usize];
    channel.read_exact(&mut buf)?;
    let mut v: Value = serde_json::from_slice(&buf)?;
    ensure!(v["v"] == 1 && v["id"] == id, "invalid reply");
    if let Some(s) = v["error"].as_str() {
        bail!("{s}")
    }
    Ok(v["result"].take())
}
fn create(pipe: &str, first: bool) -> Result<NamedPipeServer> {
    let mut sd = security::descriptor()?;
    let mut attr = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_mut_ptr().cast(),
        bInheritHandle: 0,
    };
    // SAFETY: Windows copies the complete security descriptor before this function returns.
    Ok(unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(pipe, (&raw mut attr).cast())?
    })
}
async fn handle(mut channel: NamedPipeServer, pool: Arc<Engine>) -> Result<()> {
    let mut len = [0; 4];
    channel.read_exact(&mut len).await?;
    let sz = u32::from_le_bytes(len);
    ensure!(sz <= MAX, "invalid frame");
    let mut buf = vec![0; sz as usize];
    channel.read_exact(&mut buf).await?;
    let mut q: Value = serde_json::from_slice(&buf)?;
    let id = q["id"].take();
    ensure!(q["v"] == 1 && id.is_string(), "invalid protocol");
    let method = q["method"].as_str().context("missing method")?.to_owned();
    let params = q["params"].take();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_flag = cancel.clone();
    let task = tokio::task::spawn_blocking(move || pool.dispatch(&method, &params, &worker_flag));
    let mut extra = [0; 1];
    let result = tokio::select! {
        v=task=>v?,
        _=channel.read(&mut extra)=>{cancel.store(true,Ordering::Relaxed);return Ok(())}
    };
    let response = match result {
        Ok(v) => json!({"v":1,"id":id,"result":v}),
        Err(e) => json!({"v":1,"id":id,"error":format!("{e:#}")}),
    };
    let mut bytes = serde_json::to_vec(&response)?;
    if bytes.len() > MAX as usize {
        bytes = serde_json::to_vec(
            &json!({"v":1,"id":id,"error":"reply too large; use a smaller limit"}),
        )?;
    }
    channel
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .await?;
    channel.write_all(&bytes).await?;
    channel.flush().await?;
    Ok(())
}
pub async fn serve(pool: Arc<Engine>, mounted: bool) -> Result<()> {
    let pipe = format!(r"\\.\pipe\arke-adp-{}", uuid());
    let mut server = create(&pipe, true)?;
    let path = pool.home.join("runtime.json");
    persist(
        &path,
        &serde_json::to_vec(
            &json!({"v":1,"pipe":pipe,"volume":format!("{}:\\",pool.cfg.letter),"mounted":mounted,"demo":pool.cfg.demo,"pid":std::process::id()}),
        )?,
    )?;
    let mut peers = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            ready=server.connect()=>{
                ready?;
                let next=create(&pipe,false)?;
                let client=std::mem::replace(&mut server,next);
                let shared=pool.clone();
                peers.spawn(async move {handle(client,shared).await});
            }
            Some(res)=peers.join_next()=>if let Err(e)=res{eprintln!("IPC worker stopped: {e}");},
            _=tokio::time::sleep(Duration::from_millis(100))=>{}
        }
        if pool.stop.load(Ordering::Relaxed) {
            break;
        }
    }
    fs::remove_file(path)?;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while peers.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

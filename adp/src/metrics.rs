//! Per-process I/O totals, without paths, credentials, identifiers or file contents.
//! Nested spans overlap. Consumers compare differences between two snapshots.
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

#[derive(Default)]
struct Counter {
    calls: AtomicU64,
    bytes: AtomicU64,
    nanos: AtomicU64,
}
impl Counter {
    fn snapshot(&self) -> Value {
        json!({"calls":self.calls.load(Relaxed),"bytes":self.bytes.load(Relaxed),"ns":self.nanos.load(Relaxed)})
    }
}
pub(crate) struct Span<'a>(&'a Counter, Instant);
impl Drop for Span<'_> {
    fn drop(&mut self) {
        self.0
            .nanos
            .fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}
macro_rules! series {
    ($($name:ident),*)=>{
        #[derive(Default)]
        pub(crate) struct Metrics { $($name:Counter),* }
        impl Metrics {
            $(pub fn $name(&self,bytes:u64)->Span<'_>{
                self.$name.calls.fetch_add(1,Relaxed);
                self.$name.bytes.fetch_add(bytes,Relaxed);
                Span(&self.$name, Instant::now())
            })*
            pub fn snapshot(&self)->Value {json!({$(stringify!($name):self.$name.snapshot()),*})}
        }
    };
}
series!(
    read,
    write,
    resize,
    flush,
    stage_write,
    stage_flush,
    space,
    node,
    download,
    sequence,
    range_fetch,
    upload,
    snapshot_copy,
    freeze,
    takeover,
    detach,
    upload_digest,
    remote_upload,
    cache_write,
    cache_fill,
    placement,
    listing,
    aligned,
    notification_overflow
);

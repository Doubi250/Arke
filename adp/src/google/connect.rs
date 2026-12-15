//! Count actual connector calls, including TLS and proxy setup. Reused
//! connections don't add any samples. No addresses or request data are stored.
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Instant,
};
use tower::{Layer, Service};

#[derive(Default)]
pub(super) struct Totals {
    pub(super) attempts: AtomicU64,
    pub(super) micros: AtomicU64,
}
#[derive(Clone, Default)]
pub(super) struct Connections(pub(super) Arc<Totals>);

#[derive(Clone)]
pub(super) struct Timed<S> {
    inner: S,
    totals: Arc<Totals>,
}

impl<S> Layer<S> for Connections {
    type Service = Timed<S>;
    fn layer(&self, inner: S) -> Timed<S> {
        Timed {
            inner,
            totals: self.0.clone(),
        }
    }
}

impl<S: Service<R>, R> Service<R> for Timed<S>
where
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, req: R) -> Self::Future {
        let totals = self.totals.clone();
        let start = Instant::now();
        let call = self.inner.call(req);
        Box::pin(async move {
            let response = call.await;
            totals.attempts.fetch_add(1, Relaxed);
            totals
                .micros
                .fetch_add(start.elapsed().as_micros() as u64, Relaxed);
            response
        })
    }
}

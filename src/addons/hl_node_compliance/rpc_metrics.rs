//! RPC request metrics for the servers rebuilt by [`super::server_restart`].
//!
//! reth attaches its own metrics layer to the servers it starts, but that layer is private to
//! `reth-rpc-builder`, so the replacement servers cannot reuse it. This is the same layer with the
//! same metric names and labels: the replacements keep updating the `reth_rpc_server_*` series
//! that reth's servers registered.

use std::{collections::HashMap, sync::Arc, time::Instant};

use jsonrpsee::{
    MethodResponse, RpcModule,
    core::middleware::{Batch, Notification},
    server::middleware::rpc::RpcServiceT,
    types::Request,
};
use reth_metrics::{
    Metrics,
    metrics::{self, Counter, Histogram},
};
use tower::Layer;

/// Layer that records RPC metrics for one server.
#[derive(Clone, Debug)]
pub(super) struct RpcMetricsLayer {
    metrics: Arc<RpcMetrics>,
}

#[derive(Debug)]
struct RpcMetrics {
    connections: RpcServerConnectionMetrics,
    /// Only the methods the server knows, so that clients cannot create series at will.
    calls: HashMap<&'static str, RpcServerCallMetrics>,
}

impl RpcMetricsLayer {
    /// `transport` is the label reth uses: `http`, `ws` or `ipc`.
    pub(super) fn new(module: &RpcModule<()>, transport: &'static str) -> Self {
        let connections = RpcServerConnectionMetrics::new_with_labels(&[("transport", transport)]);
        let calls = module
            .method_names()
            .map(|method| (method, RpcServerCallMetrics::new_with_labels(&[("method", method)])))
            .collect();
        Self { metrics: Arc::new(RpcMetrics { connections, calls }) }
    }
}

impl<S> Layer<S> for RpcMetricsLayer {
    type Service = RpcMetricsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RpcMetricsService::new(inner, self.metrics.clone())
    }
}

/// Created once per connection, and dropped when the connection closes.
#[derive(Debug)]
pub(super) struct RpcMetricsService<S> {
    inner: S,
    metrics: Arc<RpcMetrics>,
}

impl<S> RpcMetricsService<S> {
    fn new(inner: S, metrics: Arc<RpcMetrics>) -> Self {
        metrics.connections.connections_opened_total.increment(1);
        Self { inner, metrics }
    }
}

impl<S> Drop for RpcMetricsService<S> {
    fn drop(&mut self) {
        self.metrics.connections.connections_closed_total.increment(1);
    }
}

impl<S> RpcServiceT for RpcMetricsService<S>
where
    S: RpcServiceT<MethodResponse = MethodResponse> + Send + Sync + Clone + 'static,
{
    type MethodResponse = S::MethodResponse;
    type NotificationResponse = S::NotificationResponse;
    type BatchResponse = S::BatchResponse;

    fn call<'a>(&self, req: Request<'a>) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        let metrics = self.metrics.clone();
        let method = metrics.calls.get_key_value(req.method.as_ref()).map(|(name, _)| *name);

        metrics.connections.requests_started_total.increment(1);
        if let Some(call) = method.and_then(|method| metrics.calls.get(method)) {
            call.started_total.increment(1);
        }

        let started_at = Instant::now();
        let fut = self.inner.call(req);
        async move {
            let response = fut.await;
            let elapsed = started_at.elapsed();

            metrics.connections.requests_finished_total.increment(1);
            metrics.connections.request_time_seconds.record(elapsed);
            if let Some(call) = method.and_then(|method| metrics.calls.get(method)) {
                call.time_seconds.record(elapsed);
                if response.is_success() {
                    call.successful_total.increment(1);
                } else {
                    call.failed_total.increment(1);
                }
            }
            response
        }
    }

    fn batch<'a>(&self, req: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let metrics = self.metrics.clone();

        metrics.connections.batches_started_total.increment(1);
        for entry in req.iter().flatten() {
            if let Some(call) = metrics.calls.get(entry.method_name()) {
                call.batched_total.increment(1);
            }
        }

        let started_at = Instant::now();
        let fut = self.inner.batch(req);
        async move {
            let response = fut.await;
            metrics.connections.batches_finished_total.increment(1);
            metrics.connections.batch_response_time_seconds.record(started_at.elapsed());
            response
        }
    }

    fn notification<'a>(
        &self,
        n: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        self.inner.notification(n)
    }
}

/// Metrics for the RPC connections
#[derive(Metrics, Clone)]
#[metrics(scope = "rpc_server.connections")]
struct RpcServerConnectionMetrics {
    /// The number of connections opened
    connections_opened_total: Counter,
    /// The number of connections closed
    connections_closed_total: Counter,
    /// The number of requests started
    requests_started_total: Counter,
    /// The number of requests finished
    requests_finished_total: Counter,
    /// Response for a single request/response pair
    request_time_seconds: Histogram,
    /// The number of batch requests started
    batches_started_total: Counter,
    /// The number of batch requests finished
    batches_finished_total: Counter,
    /// Response time for a batch request
    batch_response_time_seconds: Histogram,
}

/// Metrics for the RPC calls
#[derive(Metrics, Clone)]
#[metrics(scope = "rpc_server.calls")]
struct RpcServerCallMetrics {
    /// The number of calls started
    started_total: Counter,
    /// The number of successful calls
    successful_total: Counter,
    /// The number of failed calls
    failed_total: Counter,
    /// The number of calls received as batch entries.
    ///
    /// jsonrpsee dispatches batch entries without invoking `call`, so only their volume is known;
    /// they are not part of the other call metrics.
    batched_total: Counter,
    /// Response for a single call
    time_seconds: Histogram,
}

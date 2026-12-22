//! The fakes and seeds Vigie's unit tests share. No fake listens on a socket: an HTTP fake is an in-process host
//! ([`mount_unique`]) that `vigie_core::http::HttpClient` reaches by its made-up host name.

pub mod channels;
pub mod db;
pub mod fake_mcp;
pub mod mimic;
pub mod omp;
pub mod seeds;
pub mod slack;
pub mod webhook;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use vigie_core::http::{HostFuture, HostRequest, HttpFailure, InProcessHost, mount_host};

static NEXT_HOST: AtomicU64 = AtomicU64::new(1);

/// Mount `host` under a host name no other fake of this process has (`http://<prefix>-<n>.fake`): its base URL.
pub fn mount_unique(prefix: &str, host: Arc<dyn InProcessHost>) -> String {
    let name = format!(
        "{prefix}-{}.fake",
        NEXT_HOST.fetch_add(1, Ordering::Relaxed)
    );
    mount_host(&name, host);
    format!("http://{name}")
}

struct DeadHost;

impl InProcessHost for DeadHost {
    fn handle(&self, _: HostRequest) -> HostFuture {
        Box::pin(std::future::ready(Err(HttpFailure::Transport(
            "tcp connect error: Connection refused".to_owned(),
        ))))
    }
}

/// The base URL (`http://dead-<n>.fake`) of a host nothing answers: every request fails to connect.
pub fn dead_url() -> String {
    mount_unique("dead", Arc::new(DeadHost))
}

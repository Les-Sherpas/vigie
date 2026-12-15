//! Shared by the MCP auth suites: a scripted in-process HTTP host and a temp config/state dir pair.

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use serde_json::Value;
use vigie_core::Env;
use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply};

type Script = dyn Fn(&HostRequest) -> RawReply + Send + Sync;

/// A host answering every request from `script`, remembering each request it got.
pub struct Scripted {
    script: Box<Script>,
    pub seen: Mutex<Vec<HostRequest>>,
}

impl Scripted {
    pub fn mount(
        prefix: &str,
        script: impl Fn(&HostRequest) -> RawReply + Send + Sync + 'static,
    ) -> (String, Arc<Scripted>) {
        let host = Arc::new(Scripted {
            script: Box::new(script),
            seen: Mutex::new(Vec::new()),
        });
        let base = vigie_testkit::mount_unique(prefix, host.clone());
        (format!("{base}/mcp"), host)
    }

    pub fn requests(&self) -> Vec<HostRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl InProcessHost for Scripted {
    fn handle(&self, request: HostRequest) -> HostFuture {
        let answer = (self.script)(&request);
        self.seen.lock().unwrap().push(request);
        Box::pin(std::future::ready(Ok(answer)))
    }
}

pub fn status(code: u16) -> RawReply {
    RawReply {
        status: code,
        headers: Vec::new(),
        body: String::new(),
    }
}

pub fn json_body(body: &Value) -> RawReply {
    RawReply {
        status: 200,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.to_string(),
    }
}

/// An env whose config and state dirs live under `dir`.
pub fn env_in(dir: &std::path::Path) -> Env {
    Env::empty()
        .with("HOME", dir.to_string_lossy())
        .with("VIGIE_UNDER_TEST", "1")
        .with("VIGIE_STATE_DIR", dir.join("state").to_string_lossy())
        .with("VIGIE_CONFIG_DIR", dir.join("config").to_string_lossy())
}

pub fn write_mcp_json(dir: &std::path::Path, config: &Value) {
    let file = dir.join("config").join("mcp.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, config.to_string()).unwrap();
}

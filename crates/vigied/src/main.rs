//! `vigied`, Vigie's daemon: one process serving the HTTP API over `vigie.db` (spec §1.2). It reads no arguments: the
//! environment names the state and config dirs (`VIGIE_STATE_DIR`, `VIGIE_CONFIG_DIR`) and may override `vigie.json`.

mod boot;
mod config;
mod logs;

use std::process::ExitCode;

use vigie_core::Env;

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("vigied: no async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(boot::run(Env::process())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if tracing::dispatcher::has_been_set() {
                tracing::error!("{e}");
            } else {
                eprintln!("vigied: {e}");
            }
            ExitCode::FAILURE
        }
    }
}

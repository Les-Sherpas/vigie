//! What every Vigie crate shares and that needs no db: the clock, the environment, the error kinds and their HTTP
//! answer, ids, levels, citations, JSON as JS prints it, time, the HTTP client, templates, `vigie.json` and the state
//! and config dirs. The async parts (`Clock::sleep`, the HTTP client) are behind the `rt` feature, the axum answer
//! behind `axum`.

pub mod citation;
pub mod clock;
pub mod config;
pub mod digest;
pub mod env;
pub mod errors;
pub mod http;
pub mod ids;
pub mod iso;
pub mod json;
pub mod levels;
pub mod pyfloat;
pub mod state;
pub mod template;

pub use clock::{Clock, FakeClock, FixedClock, SystemClock, clock_from_env};
pub use env::Env;
pub use errors::Error;
pub use state::{ConfigDir, StateDir};

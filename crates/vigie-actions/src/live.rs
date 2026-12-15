//! What the actions' routes (and the verbs) reach outside the db, once per `vigied`: the order tasks'
//! deps, and a factory of the clients a draft or a send reads and writes
//! through. Production builds it from the daemon's env ([`ActionDeps::live`]); a test hands its own fakes to
//! [`ActionDeps::new`].

use std::sync::{Arc, Mutex};

use vigie_channels::exec::Exec;
use vigie_channels::mcp::HttpMcpOpener;
use vigie_core::{Clock, Env, Error};
use vigie_db::Db;
use vigie_model::MimicClient;

use super::followup_order::{OrderDeps, OrderTasks};
use super::reply_deps::{LiveDeps, live_deps};

/// The factory of a draft's and a send's clients.
pub type Clients = Arc<dyn Fn() -> Result<LiveDeps, Error> + Send + Sync>;

/// The actions' deps.
#[derive(Clone)]
pub struct ActionDeps {
    /// What a calendar order's task runs on, and the tasks it runs as.
    pub orders: OrderDeps,
    clients: Clients,
}

impl std::fmt::Debug for ActionDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionDeps")
            .field("orders", &self.orders)
            .finish_non_exhaustive()
    }
}

impl ActionDeps {
    /// The actions over these deps; `clients` builds the drafts' and sends' clients at each call.
    pub fn new(
        orders: OrderDeps,
        clients: impl Fn() -> Result<LiveDeps, Error> + Send + Sync + 'static,
    ) -> ActionDeps {
        ActionDeps {
            orders,
            clients: Arc::new(clients),
        }
    }

    /// The live actions: Mimic as `mimic.url` and the key say, MCP servers as `config/mcp.json` lists them
    /// (Slack's included), each opened at its first use.
    pub fn live(
        db: Arc<Mutex<Db>>,
        env: &Env,
        clock: Arc<dyn Clock>,
        mimic: MimicClient,
        exec: Arc<dyn Exec>,
        tasks: OrderTasks,
    ) -> ActionDeps {
        let calendar = HttpMcpOpener {
            env: env.clone(),
            exec: Arc::clone(&exec),
        };
        let orders = OrderDeps::new(db, mimic.clone(), Arc::new(calendar), clock, tasks);
        let (env, exec) = (env.clone(), exec);
        ActionDeps::new(orders, move || {
            live_deps(&env, Arc::clone(&exec), mimic.clone())
        })
    }

    /// The clients a draft or a send runs on (a fresh set per call: a session opened once serves that call only).
    pub fn clients(&self) -> Result<LiveDeps, Error> {
        (self.clients)()
    }
}

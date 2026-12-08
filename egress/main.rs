mod dial;
mod policy;
mod proxy;

use std::fs;
use std::io;
use std::net;
use std::path::Path;
use std::sync::Arc;

use boreal_common::{netns, os};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const LISTEN: &str = "127.0.0.1:18080";
const USER: &str = "boreal-egress";
const NETNS_DIR: &str = "/run/netns";
const MAX_CONNECTIONS: usize = 256;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        return Err("usage: boreal-egress POLICY_JSON".into());
    };
    let rules = policy::parse(&fs::read_to_string(path)?)?;
    if rules.is_empty() {
        return Err("no egress listeners configured".into());
    }

    // Namespace changes and credential changes must precede the runtime's threads.
    let bound = rules
        .into_iter()
        .map(|(name, rules)| {
            let ns = Path::new(NETNS_DIR).join(format!("boreal-worker-{name}"));
            netns::bind_tcp_in_netns(&ns, LISTEN).map(|listener| (listener, rules))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if os::user_by_name(USER).map_err(|e| e.detail())?.uid() == 0 {
        return Err("boreal-egress must not run as UID 0".into());
    }
    netns::drop_privileges(USER, &[])?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(bound))?;
    Ok(())
}

async fn run(bound: Vec<(net::TcpListener, policy::Rules)>) -> io::Result<()> {
    let global = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let dialer = Arc::new(dial::Dialer::new());
    let mut listeners = JoinSet::new();
    for (listener, rules) in bound {
        listeners.spawn(proxy::serve(
            TcpListener::from_std(listener)?,
            Arc::new(rules),
            Arc::clone(&dialer),
            Arc::clone(&global),
        ));
    }
    listeners
        .join_next()
        .await
        .ok_or_else(|| io::Error::other("no egress listeners"))??
}

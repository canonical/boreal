use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use tokio::{net::TcpStream, sync::Semaphore, task, time};

use crate::policy::{self, Target};

const DNS_WORKERS: usize = 16;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ADDRESSES: usize = 32;

pub enum Error {
    Busy,
    Forbidden,
    Unavailable,
}

pub struct Dialer(Arc<Semaphore>);

impl Dialer {
    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(DNS_WORKERS)))
    }

    pub async fn connect(&self, target: &Target) -> Result<TcpStream, Error> {
        let permit = Arc::clone(&self.0)
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let name = format!("{}.", target.host());
        let port = target.port();
        let lookup = task::spawn_blocking(move || {
            // Hold the permit even if the waiting request times out: libc DNS cannot be cancelled.
            let _permit = permit;
            let addresses = (name.as_str(), port)
                .to_socket_addrs()
                .map_err(|_| Error::Unavailable)?;
            check(
                addresses,
                &local_addresses().map_err(|_| Error::Unavailable)?,
            )
        });
        let addresses = time::timeout(RESOLVE_TIMEOUT, lookup)
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)??;

        // Connect numerically; another lookup could return a different address.
        time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addresses.as_slice()))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)
    }
}

fn check(
    addresses: impl Iterator<Item = SocketAddr>,
    local: &HashSet<IpAddr>,
) -> Result<Vec<SocketAddr>, Error> {
    let mut checked = Vec::new();
    for address in addresses {
        let ip = address.ip().to_canonical();
        if !policy::public_or_private(ip) || local.contains(&ip) {
            return Err(Error::Forbidden);
        }
        if checked.len() == MAX_ADDRESSES {
            return Err(Error::Unavailable);
        }
        checked.push(SocketAddr::new(ip, address.port()));
    }
    if checked.is_empty() {
        return Err(Error::Unavailable);
    }
    Ok(checked)
}

fn local_addresses() -> io::Result<HashSet<IpAddr>> {
    struct Interfaces(*mut libc::ifaddrs);

    impl Drop for Interfaces {
        fn drop(&mut self) {
            // The head pointer came from a successful getifaddrs call.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }

    let mut head = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let interfaces = Interfaces(head);
    let mut current = interfaces.0;
    let mut local = HashSet::new();
    // getifaddrs owns a linked list of family-tagged sockaddr structures.
    while let Some(entry) = unsafe { current.as_ref() } {
        current = entry.ifa_next;
        let Some(socket) = (unsafe { entry.ifa_addr.as_ref() }) else {
            continue;
        };
        let address = match i32::from(socket.sa_family) {
            libc::AF_INET => {
                let addr = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
                IpAddr::V4(Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()))
            }
            libc::AF_INET6 => {
                let addr = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr))
            }
            _ => continue,
        };
        local.insert(address.to_canonical());
    }
    if local.is_empty() {
        return Err(io::Error::other("no local interface addresses"));
    }
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mixed_dns_answer_cannot_reach_local_interfaces() {
        let local = HashSet::from(["192.168.1.10".parse().unwrap()]);
        let safe = "192.168.1.20:80".parse().unwrap();
        assert!(check([safe].into_iter(), &local).is_ok());
        for unsafe_addr in [
            "[::ffff:192.168.1.10]:80",
            "192.168.1.10:80",
            "127.0.0.1:80",
        ] {
            assert!(matches!(
                check([safe, unsafe_addr.parse().unwrap()].into_iter(), &local),
                Err(Error::Forbidden),
            ));
        }
        assert!(matches!(
            check(std::iter::empty(), &local),
            Err(Error::Unavailable)
        ));
    }
}

//! Automatic port publishing: the TCP ports that running containers publish through the
//! Docker API become NAT host forwards, so `docker run -p 8080:80 nginx` is reachable at
//! `http://localhost:8080` on Windows without any extra step.
//!
//! A [`DockerPublisher`] runs inside the VM process (`myvm boot --docker-publish`). Every
//! poll interval it reads `GET /containers/json` through the API forward, works out the
//! desired host forwards, and adds or removes only the forwards it created itself. The
//! pure parts ([`desired_forwards`], [`PublishState::plan`], [`PublishState::reconcile`])
//! take no sockets, so they are unit-tested directly.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use devices::{NetControl, PortForward};

use super::api::{self, ContainerSummary};

/// How often the engine is asked for its containers.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Shutdown is noticed within this slice even while waiting for the next poll.
const STOP_CHECK: Duration = Duration::from_millis(100);

/// Where the publisher finds the engine and where published ports listen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishTarget {
    /// Host port of the API forward (`127.0.0.1:<api_port>` reaches the engine).
    pub api_port: u16,
    /// Host address that published container ports listen on.
    pub publish_addr: Ipv4Addr,
}

impl PublishTarget {
    /// Parse `<api-port>[,<publish-addr>]`, e.g. `2375` or `2375,0.0.0.0`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (port_text, addr_text) = match text.split_once(',') {
            Some((port, addr)) => (port, Some(addr)),
            None => (text, None),
        };
        let api_port = port_text
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("'{text}': expected <api-port>[,<publish-addr>]"))?;
        let publish_addr = match addr_text {
            Some(addr) => addr
                .trim()
                .parse::<Ipv4Addr>()
                .map_err(|_| format!("'{text}': '{}' is not an IPv4 address", addr.trim()))?,
            None => Ipv4Addr::LOCALHOST,
        };
        Ok(Self { api_port, publish_addr })
    }
}

/// The host forwards that the running containers call for, keyed by host port.
///
/// Only TCP ports with a `PublicPort` count. IPv4 and IPv6 entries for the same port
/// collapse into one forward, and the API's own port is never published.
pub fn desired_forwards(containers: &[ContainerSummary], target: PublishTarget) -> BTreeMap<u16, PortForward> {
    let mut out = BTreeMap::new();
    for container in containers {
        for port in &container.ports {
            if port.kind != "tcp" {
                continue;
            }
            let Some(public) = port.public_port else { continue };
            if public == 0 || public == target.api_port {
                continue;
            }
            out.entry(public).or_insert(PortForward {
                host_addr: target.publish_addr,
                host_port: public,
                guest_port: public,
            });
        }
    }
    out
}

/// Host-side forward control. [`NetControl`] implements it; tests use a fake.
pub trait ForwardControl {
    fn add(&mut self, fwd: PortForward) -> io::Result<()>;
    fn remove(&mut self, fwd: PortForward) -> bool;
}

impl ForwardControl for NetControl {
    fn add(&mut self, fwd: PortForward) -> io::Result<()> {
        self.add_forward(fwd)
    }

    fn remove(&mut self, fwd: PortForward) -> bool {
        self.remove_forward(fwd.host_addr, fwd.host_port)
    }
}

/// What one reconcile pass changes on the host.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PublishPlan {
    pub add: Vec<PortForward>,
    pub remove: Vec<PortForward>,
}

/// The forwards this publisher created, and the host ports whose last add failed.
///
/// A failed port is not retried until it leaves the desired set and comes back, so a busy
/// host port produces one warning instead of one per poll.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PublishState {
    created: BTreeMap<u16, PortForward>,
    failed: BTreeSet<u16>,
}

impl PublishState {
    /// Forwards this publisher currently owns, by host port.
    #[cfg(test)]
    pub fn created(&self) -> &BTreeMap<u16, PortForward> {
        &self.created
    }

    /// Decide what to add and remove to reach `desired`, without touching the host.
    /// Forwards not created by this publisher are never listed for removal.
    pub fn plan(&self, desired: &BTreeMap<u16, PortForward>) -> PublishPlan {
        let remove = self
            .created
            .iter()
            .filter(|(port, _)| !desired.contains_key(port))
            .map(|(_, fwd)| *fwd)
            .collect();
        let add = desired
            .iter()
            .filter(|(port, _)| !self.created.contains_key(port) && !self.failed.contains(port))
            .map(|(_, fwd)| *fwd)
            .collect();
        PublishPlan { add, remove }
    }

    /// Bring the host in line with `desired`, recording what succeeded and what failed.
    pub fn reconcile(&mut self, desired: &BTreeMap<u16, PortForward>, control: &mut dyn ForwardControl) {
        // A port that left the engine's list is forgotten, so it is retried when it returns.
        self.failed.retain(|port| desired.contains_key(port));
        let plan = self.plan(desired);
        for fwd in plan.remove {
            self.created.remove(&fwd.host_port);
            if control.remove(fwd) {
                log::info!("unpublished tcp {}:{} -> guest {}", fwd.host_addr, fwd.host_port, fwd.guest_port);
            }
        }
        for fwd in plan.add {
            match control.add(fwd) {
                Ok(()) => {
                    log::info!("published tcp {}:{} -> guest {}", fwd.host_addr, fwd.host_port, fwd.guest_port);
                    self.created.insert(fwd.host_port, fwd);
                }
                Err(e) => {
                    if self.failed.insert(fwd.host_port) {
                        log::warn!(
                            "cannot publish tcp {}:{} for a container: {e} (not retried until the port is released)",
                            fwd.host_addr,
                            fwd.host_port
                        );
                    }
                }
            }
        }
    }

    /// Forget everything. Used when the NAT is replaced, because its forwards went with it.
    pub fn forget(&mut self) {
        self.created.clear();
        self.failed.clear();
    }
}

/// The machine currently running, as seen by the publisher. `generation` changes every time
/// the machine is replaced, so the publisher knows to forget its forwards.
#[derive(Default)]
struct Slot {
    generation: u64,
    net: Option<NetControl>,
}

/// Background thread that keeps the host's published ports in step with the engine.
pub struct DockerPublisher {
    slot: Arc<Mutex<Slot>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DockerPublisher {
    /// Start the `myvm-docker-publish` thread. It does nothing until [`set_machine`](Self::set_machine)
    /// gives it a NAT to publish through.
    pub fn start(target: PublishTarget) -> io::Result<Self> {
        let slot = Arc::new(Mutex::new(Slot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let slot = Arc::clone(&slot);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("myvm-docker-publish".into())
                .spawn(move || run(target, &slot, &stop))?
        };
        Ok(Self { slot, stop, thread: Some(thread) })
    }

    /// Point the publisher at the NAT of the machine that now runs, or at `None` once it has
    /// stopped. Call this again after a guest reset rebuilds the machine.
    pub fn set_machine(&self, net: Option<NetControl>) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        slot.generation += 1;
        slot.net = net;
    }
}

impl Drop for DockerPublisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run(target: PublishTarget, slot: &Mutex<Slot>, stop: &AtomicBool) {
    let mut state = PublishState::default();
    let mut seen_generation: Option<u64> = None;
    while !stop.load(Ordering::Acquire) {
        let (generation, net) = {
            let slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            (slot.generation, slot.net.clone())
        };
        if seen_generation != Some(generation) {
            state.forget();
            seen_generation = Some(generation);
        }
        if let Some(mut net) = net {
            // A failed poll changes nothing: the engine may just be busy or restarting.
            match api::containers(target.api_port) {
                Ok(list) => state.reconcile(&desired_forwards(&list, target), &mut net),
                Err(e) => log::debug!("docker publish: engine not answering yet: {e}"),
            }
        }
        wait_for_next_poll(stop);
    }
}

fn wait_for_next_poll(stop: &AtomicBool) {
    let deadline = Instant::now() + POLL_INTERVAL;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(STOP_CHECK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: PublishTarget = PublishTarget { api_port: 2375, publish_addr: Ipv4Addr::LOCALHOST };

    /// A realistic `GET /containers/json` body: IPv4 and IPv6 bindings of the same port,
    /// UDP, unpublished ports, and a container that publishes the API port itself.
    const SAMPLE: &str = r#"[
      {"Id":"4f1c","Names":["/web"],"Image":"nginx","State":"running","Status":"Up 3 minutes",
       "Ports":[
         {"IP":"0.0.0.0","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},
         {"IP":"::","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},
         {"PrivatePort":443,"Type":"tcp"},
         {"IP":"0.0.0.0","PrivatePort":53,"PublicPort":5353,"Type":"udp"}
       ]},
      {"Id":"9ab2","Names":["/db"],"Image":"redis","State":"running","Status":"Up 1 minute",
       "Ports":[
         {"IP":"0.0.0.0","PrivatePort":6379,"PublicPort":6380,"Type":"tcp"},
         {"IP":"::","PrivatePort":6379,"PublicPort":6380,"Type":"tcp"},
         {"IP":"0.0.0.0","PrivatePort":2375,"PublicPort":2375,"Type":"tcp"}
       ]},
      {"Id":"c0de","Names":["/idle"],"Image":"alpine","State":"running","Status":"Up 9 seconds","Ports":[]}
    ]"#;

    fn fwd(port: u16) -> PortForward {
        PortForward { host_addr: Ipv4Addr::LOCALHOST, host_port: port, guest_port: port }
    }

    fn desired(ports: &[u16]) -> BTreeMap<u16, PortForward> {
        ports.iter().map(|&p| (p, fwd(p))).collect()
    }

    /// Fake NAT: records adds, fails the ports in `busy`, and remembers what is forwarded.
    #[derive(Default)]
    struct FakeNat {
        busy: BTreeSet<u16>,
        forwarded: BTreeSet<u16>,
        add_calls: Vec<u16>,
    }

    impl ForwardControl for FakeNat {
        fn add(&mut self, fwd: PortForward) -> io::Result<()> {
            self.add_calls.push(fwd.host_port);
            if self.busy.contains(&fwd.host_port) || self.forwarded.contains(&fwd.host_port) {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, "busy"));
            }
            self.forwarded.insert(fwd.host_port);
            Ok(())
        }

        fn remove(&mut self, fwd: PortForward) -> bool {
            self.forwarded.remove(&fwd.host_port)
        }
    }

    #[test]
    fn target_parses_port_and_optional_address() {
        assert_eq!(PublishTarget::parse("2375").unwrap(), TARGET);
        assert_eq!(
            PublishTarget::parse("2376,0.0.0.0").unwrap(),
            PublishTarget { api_port: 2376, publish_addr: Ipv4Addr::UNSPECIFIED }
        );
        assert!(PublishTarget::parse("0").is_err());
        assert!(PublishTarget::parse("nope").is_err());
        assert!(PublishTarget::parse("2375,not-an-ip").unwrap_err().contains("IPv4"));
    }

    #[test]
    fn sample_listing_yields_tcp_published_ports_once_each() {
        let list = api::parse_containers(SAMPLE.as_bytes()).unwrap();
        let want = desired(&[8080, 6380]);
        let got = desired_forwards(&list, TARGET);
        assert_eq!(got, want, "udp, unpublished and the API port are skipped; IPv6 duplicates merge");
        assert_eq!(got[&8080].host_addr, Ipv4Addr::LOCALHOST);
        assert_eq!(got[&8080].guest_port, 8080);
    }

    #[test]
    fn desired_forwards_uses_the_configured_publish_address() {
        let list = api::parse_containers(SAMPLE.as_bytes()).unwrap();
        let target = PublishTarget { api_port: 2375, publish_addr: Ipv4Addr::UNSPECIFIED };
        let got = desired_forwards(&list, target);
        assert!(got.values().all(|f| f.host_addr == Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    fn first_pass_adds_and_a_later_pass_removes_only_what_it_created() {
        let mut state = PublishState::default();
        let mut nat = FakeNat::default();
        // A forward the user configured in vm.toml is on the NAT but not created by the publisher.
        nat.forwarded.insert(9000);

        state.reconcile(&desired(&[8080, 6380]), &mut nat);
        assert_eq!(state.created().keys().copied().collect::<Vec<_>>(), vec![6380, 8080]);
        assert_eq!(nat.forwarded, BTreeSet::from([6380, 8080, 9000]));

        // The container with 8080 is gone; the user's 9000 must survive any pass.
        state.reconcile(&desired(&[6380]), &mut nat);
        assert_eq!(nat.forwarded, BTreeSet::from([6380, 9000]));
        assert_eq!(state.created().keys().copied().collect::<Vec<_>>(), vec![6380]);

        state.reconcile(&BTreeMap::new(), &mut nat);
        assert_eq!(nat.forwarded, BTreeSet::from([9000]));
        assert!(state.created().is_empty());
    }

    #[test]
    fn plan_lists_only_the_difference() {
        let mut state = PublishState::default();
        state.created.insert(8080, fwd(8080));
        let plan = state.plan(&desired(&[8080, 6380]));
        assert_eq!(plan, PublishPlan { add: vec![fwd(6380)], remove: vec![] });
        let plan = state.plan(&desired(&[6380]));
        assert_eq!(plan, PublishPlan { add: vec![fwd(6380)], remove: vec![fwd(8080)] });
    }

    #[test]
    fn a_failed_add_is_not_retried_until_the_port_disappears_and_returns() {
        let mut state = PublishState::default();
        let mut nat = FakeNat { busy: BTreeSet::from([8080]), ..FakeNat::default() };

        // Port 8080 is busy on the host: the add fails once...
        state.reconcile(&desired(&[8080]), &mut nat);
        assert_eq!(nat.add_calls, vec![8080]);
        // ...and is not attempted again on later polls while it stays desired.
        state.reconcile(&desired(&[8080]), &mut nat);
        state.reconcile(&desired(&[8080]), &mut nat);
        assert_eq!(nat.add_calls, vec![8080], "failed port must not be retried every poll");

        // The container goes away, so the port leaves the desired set and the failure is forgotten...
        state.reconcile(&BTreeMap::new(), &mut nat);
        assert_eq!(nat.add_calls, vec![8080], "nothing to add when nothing is desired");
        // ...so when a container publishes it again, the add is attempted once more.
        nat.busy.clear();
        state.reconcile(&desired(&[8080]), &mut nat);
        assert_eq!(nat.add_calls, vec![8080, 8080]);
        assert!(state.created().contains_key(&8080));
    }

    #[test]
    fn forget_drops_state_so_forwards_are_re_added_on_a_new_nat() {
        let mut state = PublishState::default();
        let mut old_nat = FakeNat::default();
        state.reconcile(&desired(&[8080]), &mut old_nat);

        // The guest reset rebuilt the machine: the new NAT has only the boot-time forwards.
        state.forget();
        let mut new_nat = FakeNat::default();
        state.reconcile(&desired(&[8080]), &mut new_nat);
        assert_eq!(new_nat.forwarded, BTreeSet::from([8080]));
    }

    #[test]
    fn publisher_without_a_machine_does_nothing_and_stops_cleanly() {
        // No NAT is set, so the thread never talks to the engine; dropping it must still join.
        let publisher = DockerPublisher::start(TARGET).unwrap();
        publisher.set_machine(None);
        drop(publisher);
    }
}

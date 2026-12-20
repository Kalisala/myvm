//! Automatic port publishing, the app's half. A [`DockerPublisher`] runs inside the VM process
//! (`myvm boot --docker-publish`). Every poll interval it reads `GET /containers/json` through the
//! API forward and reconciles the host's NAT with the containers' ports. The pure logic lives in
//! `dockerkit::publish`, which this module re-exports, so the `docker::publish::*` paths keep working.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use devices::NetControl;

use super::api;

pub use dockerkit::publish::*;

/// How often the engine is asked for its containers while nobody uses it.
const IDLE_POLL: Duration = Duration::from_secs(10);
/// How often it is asked while someone does (see [`PollPacer`]), and for how long after the last connection.
const HOT_POLL: Duration = Duration::from_secs(1);
const HOT_FOR: Duration = Duration::from_secs(30);
/// Shutdown and new connections are noticed within this slice.
const STOP_CHECK: Duration = Duration::from_millis(200);

/// The host's NAT as the publisher's forward control. The pure logic speaks [`PortForward`] and the
/// NAT speaks `devices::PortForward`, which has the same fields. (A direct `impl ForwardControl for
/// NetControl` would break the orphan rule, since both types are foreign to the app.)
struct NatForwards(NetControl);

impl ForwardControl for NatForwards {
    fn add(&mut self, fwd: PortForward) -> io::Result<()> {
        self.0.add_forward(devices::PortForward {
            host_addr: fwd.host_addr,
            host_port: fwd.host_port,
            guest_port: fwd.guest_port,
        })
    }

    fn remove(&mut self, fwd: PortForward) -> bool {
        self.0.remove_forward(fwd.host_addr, fwd.host_port)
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
    let mut pacer = PollPacer::new(IDLE_POLL, HOT_POLL, HOT_FOR);
    let mut seen_generation: Option<u64> = None;
    while !stop.load(Ordering::Acquire) {
        let (generation, net) = {
            let slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            (slot.generation, slot.net.clone())
        };
        let now = Instant::now();
        if seen_generation != Some(generation) {
            state.forget();
            pacer.reset(now);
            seen_generation = Some(generation);
        }
        if let Some(net) = net {
            let accepts = net.forward_accepts(target.api_port);
            if pacer.due(now, accepts) {
                pacer.polled(now, accepts);
                // A failed poll changes nothing: the engine may just be busy or restarting.
                match api::containers(target.api_port) {
                    Ok(list) => state.reconcile(&desired_forwards(&list, target), &mut NatForwards(net)),
                    Err(e) => log::debug!("docker publish: engine not answering yet: {e}"),
                }
            }
        }
        thread::sleep(STOP_CHECK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const TARGET: PublishTarget = PublishTarget { api_port: 2375, publish_addr: Ipv4Addr::LOCALHOST };

    #[test]
    fn publisher_without_a_machine_does_nothing_and_stops_cleanly() {
        // No NAT is set, so the thread never talks to the engine; dropping it must still join.
        let publisher = DockerPublisher::start(TARGET).unwrap();
        publisher.set_machine(None);
        drop(publisher);
    }
}

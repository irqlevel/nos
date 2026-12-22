//! Publish a port only once its data queues and poller are ready.

use alloc::boxed::Box;
use core::sync::atomic::AtomicBool;
use kcore::{pci::PciDevice, sync::TryLock, task};

use crate::{eth, hca, pci, poll_slot, Control, Port};

pub(super) fn open(dev: PciDevice, slot: usize, rss: bool, multi_tx: bool, deep: bool) -> Option<(&'static Port, net::Nic)> {
    let mut name = [0; net::device::ETH_NAME_MAX];
    let name = net::free_eth_name(&mut name)?;
    let mut pci = pci::PciIo::new(dev).ok()?;
    let mut hca = hca::open(&mut pci).ok()?;
    let Ok(data) = eth::open(&mut hca, &mut pci, rss, multi_tx, deep) else {
        hca::close(hca, &mut pci);
        return None;
    };
    // Registration is permanent. Reserve the task while the rings and
    // firmware objects are still ours to dismantle on failure.
    let Some(worker) = task::spawn_with("mlx5/poll", slot, poll_slot) else {
        alarm!("mlx5: {name}: cannot start polling task");
        eth::close(data, &mut hca, &mut pci);
        hca::close(hca, &mut pci);
        return None;
    };
    // This task starts after boot publishes PORTS. Joining here would
    // wait for a scheduler which is not yet running.
    worker.detach();
    let eth::Eth { mac, tx, rx, events, .. } = data;
    let link = events.link;
    let port: &'static Port = Box::leak(Box::new(Port {
        notify: crate::irq::Notify::new(&rx, &events.diag),
        lanes: rx.len(),
        tx_lanes: tx.len(),
        spread: AtomicBool::new(false),
        sent: Default::default(),
        rx_node: events.diag.cq_node,
        tso: Default::default(),
        bulk: Default::default(),
        tx_checksum: AtomicBool::new(false),
        rx_checksum: AtomicBool::new(false),
        tx_offloaded: Default::default(),
        rx_verified: Default::default(),
        control: TryLock::new(Control { hca, pci, events }),
        dev,
        stopped: AtomicBool::new(false),
    }));
    let Some(nic) = net::register_queues(name, mac, port, tx, rx) else {
        port.quiesce();
        return None;
    };
    say!("mlx5: {name} {} link {} (polling)", eth::Mac(mac), if link { "up" } else { "down" });
    Some((port, nic))
}

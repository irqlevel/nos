//! Module-side waits against the simulated clock and an asynchronous disk.

use crate::machine::{disk, sched};
use crate::Input;
use kcore::block::Disk;
use kcore::error::Error;
use kcore::once::OnceBox;
use kcore::time::{poll_until, Duration};

pub fn waits(r: &mut Input) {
    // A competing initializer publishes while our allocation is pending.
    let cell = OnceBox::new();
    let value = cell.get_or_try_init(|| {
        cell.get_or_try_init(|| Some(Box::new(1)));
        None
    });
    assert_eq!(value, Some(&1));

    let short = Duration::from_millis(r.range(1, 5) as u64);
    let long = Duration::from_millis(100);
    let start = sched::now();
    assert!(!poll_until(short, long, || sched::now() >= start + 25_000_000));
    // Reading the host clock advances it 100 ns.
    assert!(sched::now() - start <= short.as_nanos() + 1_000);
    let mut calls = 0;
    assert!(poll_until(long, short, || {
        calls += 1;
        calls == 2
    }));
    assert!(poll_until(Duration::zero(), long, || true));

    let mut dev = disk::Disk::new("vda", 512, 2048, disk::Media::new());
    dev.seed_chaos(r.u64());
    // The block layer reserves one page for an unaligned start.
    dev.take_async(8192, 4);
    disk::insert(0, dev);
    disk::register(0).expect("register test disk");
    let q = Disk::open("vda").unwrap().into_queue(true, "waits", 1, 4096).unwrap();

    // The disk's first interrupt is 10 us out. A 1 us wait must leave
    // the buffer with the device, even though a longer wait would succeed.
    let mut data = [0u8; 512];
    let timeout = Duration::from_nanos(1_000);
    let result = if r.bool() {
        q.read_wait(0, 0, &mut data, timeout)
    } else {
        q.write_wait(0, 0, &data, timeout)
    };
    assert_eq!(result, Err(Error::IoError));
    assert!(q.lend(0).is_none());
    kcore::task::sleep(short);
    assert_eq!(q.reap(|k, ok| assert!(k == 0 && ok)), 1);
    data.fill(r.u8());
    q.write_wait(0, 0, &data, long).unwrap();
    let mut copy = [0u8; 512];
    q.read_wait(0, 0, &mut copy, long).unwrap();
    assert_eq!(copy, data);
}

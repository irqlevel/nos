//! A Linux MD mirror or stripe on two independent volatile media. Make
//! both superblocks here, then check physical sectors after an array flush.
use crate::image::part::{self, GptHeader, GptEntry, MbrEntry};
use crate::machine::{self, disk::{self, Disk, Media}};
use crate::Input;

const PART: u64 = 128;
const OFFSET: u64 = 32;
const CAP: u64 = 128;

fn image(role: usize, mirror: bool, scenario: u8, r: &mut Input) -> Media {
    let mut m = Media::new();
    let mut entries = [MbrEntry::default(); 4];
    entries[0] = MbrEntry { status: 0, kind: 0xee, start: 1, size: 511 };
    m.write(0, &part::mbr(&entries, part::MBR_SIGNATURE));
    m.write(512, &part::gpt_header(&GptHeader {
        signature: part::GPT_SIGNATURE, header_size: 92, crc: None, my_lba: 1, alt_lba: 511,
        first_usable: 34, last_usable: 478, entry_lba: 2, entries: 4, entry_size: 128,
    }, 512));
    let entry = GptEntry {
        kind: [15, 136, 157, 161, 252, 5, 59, 77, 160, 6, 116, 63, 15, 132, 145, 30],
        first: PART, last: PART + OFFSET + CAP - 1,
    };
    m.write(1024, &part::gpt_entry(&entry, 128));
    let mut b = [0u8; 512];
    b[..4].copy_from_slice(&0xa92b4efcu32.to_le_bytes());
    b[4] = 1;
    b[16..32].fill(0x11);
    if mirror {
        b[72] = 1;
        b[80] = CAP as u8;
    } else {
        b[9] = 16;
        b[76] = 1;
        b[88] = 8;
    }
    b[92] = 2;
    b[128] = OFFSET as u8;
    b[136] = CAP as u8;
    b[144] = 8;
    b[160] = role as u8;
    b[168] = role as u8 + 1;
    b[200] = 10;
    b[208..216].fill(255);
    b[220] = 2;
    b[258] = 1;
    if role == 1 {
        match scenario {
            2 => b[160] = 0,
            3 => b[8] = 1,
            4 => b[200] = 11,
            5 => b[128..136].fill(255),
            6 => b[220..224].fill(255),
            7 => b[168] = 1,
            8 => b[208] = 1,
            9 => b[r.below(260) as usize] ^= r.u8() | 1,
            10 | 16 if mirror => b[208..216].fill(0),
            _ => (),
        }
    } else if matches!(scenario, 10 | 16) && mirror {
        b[208..216].fill(0);
    }
    let sum: u64 = b.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap()) as u64).sum();
    b[216..220].copy_from_slice(&((sum + (sum >> 32)) as u32).to_le_bytes());
    if scenario == 1 && role == 1 { b[216] ^= 1; }
    if scenario == 16 && role == 1 { m.write((PART + OFFSET) * 512, &[7]); }
    m.write((PART + 8) * 512, &b);
    m
}

fn blank() -> Media {
    let mut m = Media::new();
    let mut entries = [MbrEntry::default(); 4];
    entries[0] = MbrEntry { status: 0, kind: 0xee, start: 1, size: 8191 };
    m.write(0, &part::mbr(&entries, part::MBR_SIGNATURE));
    m.write(512, &part::gpt_header(&GptHeader {
        signature: part::GPT_SIGNATURE, header_size: 92, crc: None, my_lba: 1, alt_lba: 8191,
        first_usable: 34, last_usable: 8158, entry_lba: 2, entries: 4, entry_size: 128,
    }, 512));
    let entry = GptEntry {
        kind: [15, 136, 157, 161, 252, 5, 59, 77, 160, 6, 116, 63, 15, 132, 145, 30],
        first: PART, last: PART + 4095,
    };
    m.write(1024, &part::gpt_entry(&entry, 128));
    m
}

pub fn raid(r: &mut Input) {
    let mirror = r.u8() & 1 == 1;
    let scenario = r.u8() % 28;
    let solo = matches!(scenario, 11 | 17);
    let first = (r.u8() & 1) as usize;
    for slot in 0..if solo { 1 } else { 2 } {
        let media = image(first ^ slot, mirror, scenario, r);
        let mut d = Disk::new(["vda", "vdb"][slot], 512, 512, media);
        d.volatile = true;
        if scenario >= 18 { d.take_async(if scenario == 24 { 4096 } else { 65536 }, 8); }
        disk::insert(slot, d);
        disk::register(slot).unwrap();
    }
    if scenario == 18 {
        let bad = image(1, mirror, 1, r);
        disk::insert(2, Disk::new("vdc", 512, 512, bad));
        disk::register(2).unwrap();
    }
    if matches!(scenario, 21 | 22) {
        for (i, name) in [(2, "vdc"), (3, "vdd")] {
            disk::insert(i, Disk::new(name, 512, 8192, blank()));
            disk::register(i).unwrap();
        }
    }
    block::rust_partitions_probe();
    for name in ["vda", "vda1"] {
        let dev = block::Disk::open(name).unwrap();
        invariant!(block::claim_as(dev.handle(), c"raw").is_err(), "direct claim of {}", name);
    }
    let mut params = machine::params();
    params.cmdline = format!("raid={},{} raidgen=1234567890abcdef", u8::from(mirror), "11".repeat(16)).into_bytes();
    if scenario == 17 { params.cmdline.extend_from_slice(b" raidstrict=on"); }
    machine::set_params(params);
    let result = block::raid::boot();
    if scenario == 9 { return; }
    if scenario == 17 || (1..=8).contains(&scenario) || solo && !mirror || scenario == 16 && mirror {
        invariant!(result.is_err(), "invalid assembly {} succeeded", scenario);
        return;
    }
    let array = result.unwrap().unwrap().disk;
    invariant!(array.sectors() == if mirror { CAP } else { 2 * CAP }, "capacity");
    let mut buf = kcore::dma::DmaBuffer::new(1).unwrap();
    let data = &mut buf.as_mut_slice()[..4096];
    for (i, chunk) in data.chunks_mut(512).enumerate() { chunk.fill(i as u8 + 1); }
    invariant!(array.write(0, data, true).is_err(), "write before generation check");
    block::raid::enable_writes();
    let sector = r.below(array.sectors() - 7);
    let kill = matches!(scenario, 12..=15);
    if kill {
        disk::with(first, |d| d.dead_from = Some(d.log.len() as u64 + u64::from(scenario - 12)));
    }
    let written = array.write(sector, data, r.u8() & 1 != 0).is_ok() && array.flush().is_ok();
    if !written {
        invariant!(!mirror && kill, "lost a healthy member");
        invariant!(array.write(sector, data, false).is_err(), "stripe kept writing");
        block::raid::shutdown();
        return;
    }
    for i in 0..8 {
        let logical = sector + i;
        for slot in 0..if solo { 1 } else { 2 } {
            let role = first ^ slot;
            if !mirror && logical / 8 % 2 != role as u64 { continue; }
            if mirror && kill && role == 0 { continue; }
            let physical = if mirror { logical } else { logical / 16 * 8 + logical % 8 };
            let at = (PART + OFFSET + physical) * 512;
            disk::with(slot, |d| {
                invariant!(d.durable.bytes(at, 512) == vec![i as u8 + 1; 512], "wrong durable data");
            });
        }
    }
    data.fill(0);
    if array.read(sector, data).is_ok() {
        for (i, chunk) in data.chunks(512).enumerate() {
            invariant!(chunk.iter().all(|b| *b == i as u8 + 1), "wrong read");
        }
    } else {
        invariant!(kill && !mirror, "read failed");
    }
    if scenario >= 18 {
        use crate::machine::{cmd, sched};
        use kcore::time::Duration;
        let mut q = block::queue::Queue::new(Some(array), 4, 1, None).unwrap();
        invariant!(q.asynchronous().is_some(), "no asynchronous RAID");
        for k in 0..4 {
            q.bytes(k).unwrap().fill(42 + k as u8);
            q.start(k, 0, 4096, 8 * k as u64, true).unwrap();
        }
        let drain = |q: &mut block::queue::Queue| {
            q.kick();
            let mut seen = 0;
            while q.in_flight() > 0 {
                if let Some((k, ok)) = q.reap() {
                    invariant!(ok && (seen & (1usize << k)) == 0, "duplicate or failed completion");
                    seen |= 1usize << k;
                } else {
                    q.wait(Duration::from_secs(2));
                }
            }
        };
        drain(&mut q);
        q.start_flush(0).unwrap();
        drain(&mut q);
        for k in 0..4 {
            q.bytes(k).unwrap().fill(0);
            q.start(k, 0, 4096, 8 * k as u64, false).unwrap();
        }
        drain(&mut q);
        for k in 0..4 {
            invariant!(q.bytes(k).unwrap().iter().all(|v| *v == 42 + k as u8), "wrong asynchronous read");
        }
        if mirror && scenario == 19 {
            let name = if first == 0 { "vda1" } else { "vdb1" };
            invariant!(cmd::run(&format!("raid fail md0 {}", name)).contains("degraded"), "fail command");
            data.fill(123);
            array.write(0, data, true).unwrap();
            let start = cmd::run("raid rebuild md0");
            invariant!(start.contains("Rebuild") || start.contains("complete"), "rebuild: {}", start);
            data.fill(111);
            array.write(0, data, true).unwrap();
            sched::sleep_ns(100_000_000);
            invariant!(cmd::run("raid status md0").contains("healthy"), "rebuild did not finish");
            array.flush().unwrap();
            for i in 0..2 {
                disk::with(i, |d| invariant!(d.durable.bytes((PART + OFFSET) * 512, 4096) == vec![111; 4096],
                    "lost a foreground write during rebuild"));
            }
        }
        if mirror && scenario == 20 {
            // Both slots can be the next read. Whichever times out first
            // must never be handed the caller's DMA range again.
            disk::with(first, |d| d.late = true);
            let start = sched::now();
            array.read(0, data).unwrap();
            array.read(0, data).unwrap();
            invariant!(sched::now() - start < 11_000_000_000, "read did not fail over");
            data.fill(99);
            sched::sleep_ns(2_000_000_000);
            invariant!(data.iter().all(|v| *v == 99), "late DMA into caller");
            invariant!(cmd::run("raid status md0").contains("degraded"), "timeout was silent");
        }
        if scenario == 21 {
            let level = if mirror { "raid1" } else { "raid0" };
            let create = format!("raid create md1 {} vdc1 vdd1", level);
            cmd::run(&create);
            invariant!(block::Disk::open("md1").is_none(), "created without confirmation");
            let info = cmd::run(&format!("{} confirm", create));
            invariant!(info.contains("md1 md-"), "creation: {}", info);
            let vol = block::Disk::open("md1").unwrap();
            data.fill(73);
            vol.write(124, data, true).unwrap();
            sched::sleep_ns(200_000_000);
            invariant!(cmd::run("raid status md1").contains("healthy"), "new volume not healthy");
            data.fill(0);
            vol.read(124, data).unwrap();
            invariant!(data.iter().all(|v| *v == 73), "new volume lost data");
            cmd::run("raid create md2 raid1 vdc1 vdd1 confirm");
            invariant!(block::Disk::open("md2").is_none(), "reused claimed members");
        }
        if mirror && scenario == 22 {
            cmd::run("raid fail md0 vda1");
            invariant!(cmd::run("raid remove md0 vda1").contains("missing"), "detach failed");
            disk::with(0, |d| invariant!(d.durable.bytes((PART + 8) * 512 + 256 + first as u64 * 2, 2)
                == vec![254, 255], "detached disk still active"));
            let response = cmd::run("raid add md0 vdc1 confirm");
            sched::sleep_ns(100_000_000);
            invariant!(cmd::run("raid status md0").contains("healthy"), "replacement: {}", response);
            disk::with(2, |d| invariant!(d.durable.bytes((PART + OFFSET) * 512, 4096)
                == vec![42; 4096], "replacement was not copied"));
        }
        if mirror && scenario == 23 {
            disk::with(1, |d| d.current.write((PART + OFFSET) * 512, &[17]));
            cmd::run("raid check md0");
            sched::sleep_ns(100_000_000);
            invariant!(cmd::run("raid status md0").contains("failed"), "scrub ignored mismatch");
            invariant!(array.read(0, data).is_err(), "served inconsistent data after check");
        }
    }
    block::raid::shutdown();
}

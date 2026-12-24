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
    if matches!(scenario, 64 | 66) {
        let data = GptEntry { kind: entry.kind, first: 300, last: 450 };
        m.write(1024 + 128, &part::gpt_entry(&data, 128));
        if scenario == 66 { m.write((300 + 8) * 512, &[99]); }
    }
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
    if scenario >= 50 {
        // Independent Linux MD 1.2 + bitmap v4 encoder. One bit per 4 KiB.
        b[8] = 1;
        b[96] = 8;
        b[186] = 8;
        b[188] = 16;
        let mut map = [0u8; 512];
        map[..4].copy_from_slice(b"bitm");
        map[4] = 4;
        map[8..24].fill(0x11);
        map[24] = 10;
        map[32] = 9;
        map[40] = CAP as u8;
        map[53] = 16;
        map[56] = 5;
        if scenario == 67 { b[8] |= 2; }
        if scenario == 68 || scenario == 69 {
            b[208..216].fill(0);
            b[80] = 83;
            map[40] = 83; // ten full chunks and three sectors
            map[257] = if scenario == 68 { 0xfc } else { 0xf8 }; // padding must not count
        }
        if matches!(scenario, 50 | 51 | 62) {
            b[208..216].fill(0);
            map[256] = 1 << (role + 2);
            if scenario == 51 && role == 1 { m.write((PART + OFFSET + 24) * 512, &[77]); }
        }
        if role == 1 {
            match scenario {
                52 => map[24] = 9,
                53 => map[8] ^= 1,
                54 => map[4] = 6,
                55 => b[188] = 9,
                56 => map[48] = 2,
                57 => map[53] = 24,
                58 => map[40] -= 1,
                59 => map[64] = 90,
                60 => b[8] |= 2, // target listed in both role tables
                61 => b[96] = 1,
                62 => map[24] = 11, // intent reached disk first
                63 => map[53] = 32, // valid but conflicting geometry
                _ => (),
            }
        }
        m.write((PART + 16) * 512, &map);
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
    let scenario = r.u8() % 70;
    let mirror = mirror || scenario >= 50;
    let solo = matches!(scenario, 11 | 17 | 64..=67);
    let first = (r.u8() & 1) as usize;
    for slot in 0..if solo { 1 } else { 2 } {
        let media = image(first ^ slot, mirror, scenario, r);
        let mut d = Disk::new(["vda", "vdb"][slot], 512, 512, media);
        d.volatile = true;
        if scenario >= 18 { d.take_async(if matches!(scenario, 24 | 34) { 4096 } else { 65536 }, 8); }
        disk::insert(slot, d);
        disk::register(slot).unwrap();
    }
    if scenario == 65 {
        disk::insert(1, Disk::new("vdb", 512, 8192, blank()));
        disk::register(1).unwrap();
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
    let mut progress = String::new();
    let result = block::raid::boot(&mut progress);
    if scenario == 51 || scenario == 16 && mirror {
        invariant!(progress.contains("md0 RAID1 check failed at sector") && !progress.contains("100%"),
            "misleading failed check: {}", progress);
    }
    if scenario == 9 { return; }
    if matches!(scenario, 17 | 1..=8 | 51..=59 | 61 | 63 | 65..=67) || solo && !mirror || scenario == 16 && mirror {
        invariant!(result.is_err(), "invalid assembly {} succeeded", scenario);
        return;
    }
    let array = result.unwrap().unwrap().disk;
    if scenario == 68 || scenario == 69 {
        let status = machine::cmd::run("raid status md0");
        if scenario == 68 {
            invariant!(status.contains("1/11 marked") && progress.contains("100% (3/3 sectors)"),
                "bad partial chunk: {} {}", status, progress);
        } else {
            invariant!(status.contains("0/11 marked") && progress.contains("no marked regions")
                && !progress.contains("ETA"), "empty check: {} {}", status, progress);
        }
        return;
    }
    invariant!(array.sectors() == if mirror { CAP } else { 2 * CAP }, "capacity");
    if matches!(scenario, 50 | 62) {
        invariant!(progress.contains("md0 RAID1 check: 0% (0/8 KiB)")
            && progress.contains("100% (8/8 KiB)") && progress.contains("MiB/s ETA 00:00:00"),
            "wrong bitmap progress: {}", progress);
    } else if scenario == 10 && mirror {
        invariant!(progress.contains("100% (64/64 KiB)"), "full check: {}", progress);
    } else {
        invariant!(progress.is_empty(), "unexpected check: {}", progress);
    }
    if matches!(scenario, 0 | 11 | 60 | 64) {
        let ios = || (0..if solo { 1 } else { 2 }).map(|i| disk::with(i, |d| d.log.len())).sum::<usize>();
        let before = ios();
        let status = machine::cmd::run("raid status md0");
        let correct = if !mirror { !status.contains("MD bitmap") }
            else if scenario >= 50 { status.contains("MD bitmap v4: enabled") }
            else { status.contains("MD bitmap: disabled") };
        invariant!(correct, "bitmap state: {}", status);
        invariant!(ios() == before, "raid status issued device I/O");
        let listing = machine::cmd::run("lsblk -b");
        invariant!(ios() == before, "lsblk issued device I/O");
        let id = format!("disk:md-{}", "11".repeat(16));
        let volumes: Vec<_> = listing.lines().filter(|s| s.contains("md0")).collect();
        invariant!(volumes.len() == if solo { 1 } else { 2 }, "wrong array edges: {}", listing);
        for row in volumes {
            let row = row.trim_start_matches(['|', ' ']);
            let fields: Vec<_> = row.split_whitespace().collect();
            let health = if solo || scenario == 60 { "degraded" } else { "healthy" };
            invariant!(row.starts_with("`-md0 ") && fields.len() == 8 && fields[7] == id
                && fields[1] == if mirror { "raid1" } else { "raid0" }
                && fields[2] == (array.sectors() * 512).to_string()
                && fields[3] == (OFFSET * 512).to_string() && fields[4] == health, "bad volume: {}", row);
        }
        if scenario == 60 { invariant!(listing.contains("rebuilding"), "hidden recovery target"); }
        if scenario == 64 { invariant!(listing.contains("reserved"), "blank RAID partition missing"); }
    }
    let mut buf = kcore::dma::DmaBuffer::new(1).unwrap();
    let data = &mut buf.as_mut_slice()[..4096];
    for (i, chunk) in data.chunks_mut(512).enumerate() { chunk.fill(i as u8 + 1); }
    invariant!(array.write(0, data, true).is_err(), "write before generation check");
    if scenario == 64 {
        invariant!(block::Disk::open("vda2").is_some(), "missing blank data partition");
        invariant!(block::raid::enable_writes(), "cannot boot rebuilt member alone");
        array.write(7, data, true).unwrap();
        array.flush().unwrap();
        block::raid::shutdown();
        disk::with(0, |d| {
            let at = (PART + 16) * 512;
            invariant!(d.durable.bytes(at + 256, 1) == [3], "lost degraded intents");
            invariant!(d.durable.bytes(at + 32, 1) == [9], "advanced degraded watermark");
        });
        return;
    }
    if scenario >= 50 {
        for i in 0..2 {
            disk::with(i, |d| {
                invariant!(d.log.iter().all(|op| op.op == disk::Op::Read), "metadata before authorization");
                let reads: Vec<_> = d.log.iter().filter(|op| op.sector >= PART + OFFSET)
                    .map(|op| op.sector - PART - OFFSET).collect();
                if scenario == 60 { invariant!(reads.is_empty(), "recovery target read"); }
                else { invariant!(reads == [16, 24], "must compare exactly the union of intents"); }
            });
        }
        invariant!(block::raid::enable_writes(), "cannot enable mapped mirror");
        if scenario == 60 { crate::machine::sched::sleep_ns(200_000_000); }
        array.write(7, data, false).unwrap();
        let status = machine::cmd::run("raid status md0");
        invariant!(status.contains("MD bitmap v4: enabled, 4 KiB chunks, 2/16 marked"), "intents: {}", status);
        for i in 0..2 {
            disk::with(i, |d| {
                let base = (PART + 16) * 512;
                invariant!(d.durable.bytes(base + 256, 1) == [3], "both intents must precede data");
                let meta = d.log.iter().rposition(|op| op.sector == PART + 16).unwrap();
                let write = d.log.iter().rposition(|op| op.sector == PART + OFFSET + 7).unwrap();
                invariant!(meta < write && d.log[meta..write].iter().any(|op| op.op == disk::Op::Flush),
                    "intent not flushed before data");
            });
        }
        array.flush().unwrap();
        invariant!(machine::cmd::run("raid status md0").contains("0/16 marked"), "flush left marked chunks");
        block::raid::shutdown();
        for i in 0..2 {
            disk::with(i, |d| {
                let base = (PART + 16) * 512;
                let sb = (PART + 8) * 512;
                invariant!(d.durable.bytes(base + 256, 1) == [0], "flush left intents");
                invariant!(d.durable.bytes(sb + 8, 4) == [1, 0, 0, 0], "lost MD bitmap feature");
                invariant!(d.durable.bytes(sb + 200, 8) == d.durable.bytes(base + 24, 8)
                    && d.durable.bytes(base + 24, 8) == d.durable.bytes(base + 32, 8), "bitmap events");
            });
        }
        return;
    }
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
            let listing = cmd::run("lsblk");
            invariant!(listing.lines().any(|row| row.contains(name) && row.contains("excluded"))
                && listing.matches("degraded").count() == 2, "wrong failed leg: {}", listing);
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
        if scenario == 37 {
            filesystem_batch(array, mirror);
        } else if mirror && scenario >= 25 {
            module_queue(scenario, first);
        }
    }
    block::raid::shutdown();
}

fn filesystem_batch(array: block::Disk, mirror: bool) {
    let mut buf = kcore::dma::DmaBuffer::new(8).unwrap();
    // Break the first run in memory only, the second on disk only.
    let pieces = [(0, 0), (1, 1), (2, 2), (4, 3), (5, 4), (6, 6), (7, 7)]
        .map(|(slot, block)| block::Piece { sector: block * 8, at: slot * 4096, len: 4096 });
    for (i, page) in buf.as_mut_slice().chunks_mut(4096).enumerate() { page.fill(70 + i as u8); }
    let gap = (PART + OFFSET + 40) * 512;
    let before = [0, 1].map(|i| disk::with(i, |d| {
        d.log.clear();
        d.current.bytes(gap, 4096)
    }));
    array.write_pieces(&buf, &pieces).unwrap();
    if mirror {
        for i in 0..2 {
            disk::with(i, |d| {
                let counts: Vec<_> = d.log.iter().map(|io| io.count).collect();
                invariant!(counts == [24, 16, 16], "wrong write runs {:?}", counts);
                invariant!(d.current.bytes(gap, 4096) == before[i], "wrote across a disk gap");
                d.log.clear();
            });
        }
    }
    buf.as_mut_slice().fill(21);
    array.read_pieces(&mut buf, &pieces).unwrap();
    if mirror {
        let reads: usize = (0..2).map(|i| disk::with(i, |d| d.log.len())).sum();
        invariant!(reads == 3, "adjacent reads remained split");
    }
    for (i, page) in buf.as_slice()[..32768].chunks(4096).enumerate() {
        let expected = if i == 3 { 21 } else { 70 + i as u8 };
        invariant!(page.iter().all(|b| *b == expected), "wrong filesystem batch page {}", i);
    }
}

/// Exercise the module ABI as blkload and guest disks do. The fake
/// machine uses identity DMA addresses, so the data path is observable.
fn module_queue(scenario: u8, first: usize) {
    use crate::machine::{cmd, sched};
    use kcore::block::{Disk as Device, DiskQueue, Started};
    use kcore::time::Duration;
    let bytes = if matches!(scenario, 25 | 34) { 65536 } else { 4096 };
    let device = Device::open("md0").unwrap();
    let depth = if scenario == 48 { 32 } else { 10 };
    let q = device.into_queue(true, "raid-test", depth, bytes).unwrap();
    let counters = || {
        let status = cmd::run("raid status md0");
        let value = |key| status.split_once(key).unwrap().1.split(|c: char| !c.is_ascii_digit())
            .next().unwrap().parse::<usize>().unwrap();
        (value("issued "), value("completed inline "))
    };
    let drain = |q: &DiskQueue, count: usize| {
        q.kick();
        let mut seen = 0usize;
        let start = sched::now();
        while seen != (1 << count) - 1 {
            if q.reap(|k, ok| {
                invariant!(ok && k < count && seen & (1 << k) == 0, "failed or repeated completion {}", k);
                seen |= 1 << k;
            }) == 0 {
                q.wait(Duration::from_millis(100));
            }
            invariant!(sched::now() - start < 10_500_000_000, "batch did not drain before late DMA");
        }
    };
    for role in 0..2 {
        disk::with(role, |d| {
            d.peak = 0;
            d.log.clear();
            if scenario == 32 { d.depth = 1; }
        });
    }
    match scenario {
        25 | 34 => {
            let ptr = {
                let mut buf = q.lend(0).unwrap();
                buf.fill(61);
                buf.as_ptr() as usize
            };
            assert_eq!(q.start(0, true, 0, bytes).unwrap(), Started::InFlight);
            assert!(q.lend(0).is_none());
            drain(&q, 1);
            for role in 0..2 {
                disk::with(role, |d| {
                    if scenario == 25 {
                        invariant!(d.last_dma == ptr, "member did not share the original write buffer");
                        invariant!(d.log.len() == 1 && d.log[0].count == 128, "large mirrored command was split");
                    } else {
                        invariant!(d.log.len() == 16 && d.log.iter().all(|io| io.count == 8),
                            "ignored the member transfer limit");
                    }
                });
            }
            q.lend(0).unwrap().fill(0);
            q.start(0, false, 0, bytes).unwrap();
            drain(&q, 1);
            invariant!(q.lend(0).unwrap().iter().all(|v| *v == 61), "wrong read after direct write");
        }
        26 | 27 | 30 | 32 => {
            let write = scenario != 26;
            if scenario == 30 { disk::with(first, |d| { d.fail.insert(2); }); }
            for k in 0..8 {
                q.lend(k).unwrap().fill(k as u8 + 50);
                q.start(k, write, (k * bytes) as u64, bytes).unwrap();
            }
            q.start_flush(8).unwrap();
            drain(&q, 9);
            if scenario == 30 {
                invariant!(cmd::run("raid status md0").contains("degraded"), "failed leg still active");
            }
            for role in 0..2 {
                disk::with(role, |d| {
                    if scenario != 32 {
                        invariant!(d.peak > 1, "no parallelism on role {}", role);
                    }
                    if !write {
                        invariant!(d.log.iter().filter(|io| io.op == disk::Op::Read).count() == 4,
                            "reads not balanced");
                    } else if scenario != 30 || role != first {
                        for k in 0..8 {
                            let at = (PART + OFFSET) * 512 + k * bytes as u64;
                            invariant!(d.durable.bytes(at, bytes) == vec![k as u8 + 50; bytes], "flush overtook write");
                        }
                    }
                });
            }
        }
        28 | 29 => {
            let write = scenario == 29;
            disk::with(first, |d| d.late = true);
            if write { disk::with(1 - first, |d| d.refuse_next = 2); }
            let mut original = [0; 4];
            for k in 0..4 {
                let mut buf = q.lend(k).unwrap();
                original[k] = buf.as_ptr() as usize;
                buf.fill(80 + k as u8);
                drop(buf);
                q.start(k, write, (k * bytes) as u64, bytes).unwrap();
            }
            drain(&q, 4);
            let mut replaced = 0;
            for k in 0..4 {
                let mut buf = q.lend(k).unwrap();
                replaced += usize::from(buf.as_ptr() as usize != original[k]);
                let expected = if write { 80 } else { 42 };
                invariant!(buf.iter().all(|v| *v == expected + k as u8), "lost data on timeout");
                buf.fill(99);
            }
            invariant!(replaced == if write { 4 } else { 2 }, "wrong number of retired DMA ranges");
            sched::sleep_ns(2_000_000_000);
            for k in 0..4 {
                invariant!(q.lend(k).unwrap().iter().all(|v| *v == 99), "late DMA altered a new loan");
            }
            invariant!(cmd::run("raid status md0").contains("degraded"), "silent timeout");
        }
        31 => {
            for k in 0..3 {
                q.lend(k).unwrap().fill(70 + k as u8);
                q.start(k, true, 0, bytes).unwrap();
            }
            q.start(3, false, 0, bytes).unwrap();
            drain(&q, 4);
            invariant!(q.lend(3).unwrap().iter().all(|v| *v == 72), "overlapping operations reordered");
        }
        33 => {
            // A short transfer must preserve the untouched buffer tail,
            // even when a member is still writing the retired read page.
            q.lend(0).unwrap().fill(97);
            q.start(0, true, 512, 512).unwrap();
            drain(&q, 1);
            disk::with(first, |d| d.late = true);
            for k in 0..2 {
                q.lend(k).unwrap().fill(44);
                q.start(k, false, 512, 512).unwrap();
            }
            drain(&q, 2);
            sched::sleep_ns(2_000_000_000);
            for k in 0..2 {
                let b = q.lend(k).unwrap();
                invariant!(b[..512] == [97; 512] && b[512..].iter().all(|v| *v == 44), "short I/O overwrote tail");
            }
        }
        35 => {
            for i in 0..2 { disk::with(i, |d| d.dead_from = Some(0)); }
            for k in 0..4 {
                q.start(k, true, (k * bytes) as u64, bytes).unwrap();
            }
            q.kick();
            let start = sched::now();
            let mut seen = 0usize;
            while seen != 15 {
                if q.reap(|k, ok| {
                    invariant!(!ok && k < 4 && seen & (1 << k) == 0, "write accepted without a survivor");
                    seen |= 1 << k;
                }) == 0 { q.wait(Duration::from_millis(100)); }
                invariant!(sched::now() - start < 1_000_000_000, "lost completion on double failure");
            }
            invariant!(cmd::run("raid status md0").contains("failed"), "failed array still active");
        }
        36 => {
            disk::with(first, |d| { d.fail.insert(0); });
            for k in 0..4 {
                q.start(k, false, (k * bytes) as u64, bytes).unwrap();
            }
            drain(&q, 4);
            for k in 0..4 {
                invariant!(q.lend(k).unwrap().iter().all(|v| *v == 42 + k as u8), "bad failover read");
            }
            invariant!(cmd::run("raid status md0").contains("degraded"), "failed reader still active");
        }
        38 => {
            let (issued, inline) = counters();
            // Let the worker park after the preceding batch. A concurrent
            // operation taking the state lock may legitimately drain us.
            sched::sleep_ns(1_000_000);
            q.lend(0).unwrap().fill(97);
            q.start(0, true, 0, bytes).unwrap();
            q.kick();
            for role in 0..2 {
                disk::with(role, |d| invariant!(d.peak == 1, "kick did not issue both commands"));
            }
            invariant!(q.lend(0).is_none(), "direct request returned before DMA");
            invariant!(q.wait(Duration::from_millis(100)), "no wake for the owner");
            drain(&q, 1);
            invariant!(counters() == (issued + 1, inline + 1), "unexpected worker handoff");
        }
        39 | 40 => {
            let write = scenario == 39;
            if write { disk::with(first, |d| d.late = true); }
            // One foreground read and four queued reads leave role 1 next.
            else { disk::with(1 - first, |d| { d.fail.insert(0); }); }
            let ptr = {
                let mut buf = q.lend(0).unwrap();
                buf.fill(77);
                buf.as_ptr() as usize
            };
            q.start(0, write, 0, bytes).unwrap();
            q.kick();
            if write {
                // The consumer disappears. The watchdog must still
                // expire the member before the 11-second late write.
                sched::sleep_ns(10_300_000_000);
                invariant!(q.reap(|k, ok| assert!(ok && k == 0)) == 1, "unreaped timeout");
                let mut buf = q.lend(0).unwrap();
                invariant!(buf.as_ptr() as usize != ptr && buf.iter().all(|v| *v == 77), "retired loan lost");
                buf.fill(55);
                drop(buf);
                sched::sleep_ns(1_000_000_000);
                disk::with(first, |d| invariant!(d.current.bytes((PART + OFFSET) * 512, bytes) == vec![77; bytes],
                    "late write consumed the next loan"));
            } else {
                drain(&q, 1);
                invariant!(q.lend(0).unwrap().iter().all(|v| *v == 42), "failed reader data");
            }
            invariant!(cmd::run("raid status md0").contains("degraded"), "failure not persisted");
        }
        41 | 42 => {
            if scenario == 41 { disk::with(first, |d| d.refuse_next = 2); }
            q.lend(0).unwrap().fill(91);
            q.start(0, true, 0, bytes).unwrap();
            q.kick();
            if scenario == 42 { block::Disk::open("md0").unwrap().flush().unwrap(); }
            q.start(1, false, 0, bytes).unwrap();
            q.start_flush(2).unwrap();
            drain(&q, 3);
            invariant!(q.lend(1).unwrap().iter().all(|v| *v == 91), "read overtook direct write");
            for i in 0..2 {
                disk::with(i, |d| invariant!(d.durable.bytes((PART + OFFSET) * 512, bytes) == vec![91; bytes],
                    "flush overtook direct write"));
            }
        }
        43 => {
            let before = counters();
            invariant!(cmd::run("raid direct md0 off").contains("direct: off"), "cannot disable direct");
            q.start(0, false, 0, bytes).unwrap();
            drain(&q, 1);
            invariant!(counters() == before, "disabled path used");
            invariant!(cmd::run("raid direct md0 on").contains("direct: on"), "cannot enable direct");
            sched::sleep_ns(1_000_000);
            q.start(0, false, 0, bytes).unwrap();
            drain(&q, 1);
            invariant!(counters().0 == before.0 + 1, "no direct request");
        }
        44 | 45 => {
            disk::with(1 - first, |d| d.late = true);
            let len = if scenario == 44 { bytes } else { 512 };
            q.lend(0).unwrap().fill(71);
            q.start(0, false, 0, len).unwrap();
            drain(&q, 1);
            invariant!(cmd::run("raid status md0").contains("degraded"), "read timeout missed");
            let mut buf = q.lend(0).unwrap();
            invariant!(buf[..len].iter().all(|v| *v == 42) && buf[len..].iter().all(|v| *v == 71),
                "retry changed unrelated bytes");
            buf.fill(93);
            drop(buf);
            sched::sleep_ns(2_000_000_000);
            invariant!(q.lend(0).unwrap().iter().all(|v| *v == 93), "late direct read crossed loans");
        }
        46 => {
            // One disk is silent. Refill the other slot repeatedly
            // while the first read is still performing DMA.
            sched::sleep_ns(1_000_000);
            disk::with(1 - first, |d| d.late = true);
            for k in 0..2 { q.start(k, false, (k * bytes) as u64, bytes).unwrap(); }
            q.kick();
            let start = sched::now();
            let mut fast = None;
            // Cross two idle watchdog ticks without blocking refill.
            for n in 0..9 {
                if let Some(k) = fast {
                    sched::sleep_ns(300_000_000);
                    q.start(k, false, (k * bytes) as u64, bytes).unwrap();
                    q.kick();
                }
                let mut hit = None;
                while hit.is_none() {
                    q.reap(|k, ok| {
                        invariant!(ok && hit.replace(k).is_none(), "unexpected second completion");
                    });
                    if hit.is_none() { q.wait(Duration::from_millis(1)); }
                    invariant!(sched::now() - start < 3_000_000_000, "read {} waited behind a slow peer", n);
                }
                let k = hit.unwrap();
                invariant!(fast.is_none_or(|old| old == k), "slow slot reused");
                invariant!(q.lend(k).unwrap().iter().all(|v| *v == 42 + k as u8), "bad early read");
                invariant!(q.lend(1-k).is_none(), "uncompleted buffer returned");
                fast = Some(k);
            }
            disk::with(first, |d| invariant!(d.log.len() == 9, "refill ignored member load"));
            sched::sleep_ns(10_300_000_000 - (sched::now() - start));
            let k = 1 - fast.unwrap();
            assert_eq!(q.reap(|i, ok| assert!(ok && i == k)), 1);
            q.lend(k).unwrap().fill(97);
            sched::sleep_ns(1_000_000_000);
            invariant!(q.lend(k).unwrap().iter().all(|v| *v == 97), "late DMA into refilled slot");
        }
        47 => {
            // A second kick writes the same range while the first two
            // requests are still in flight. The flush must cover all three.
            for k in 0..3 {
                q.lend(k).unwrap().fill(90 + k as u8);
                q.start(k, true, (k % 2 * bytes) as u64, bytes).unwrap();
                if k == 1 { q.kick(); }
            }
            q.start_flush(3).unwrap();
            drain(&q, 4);
            for i in 0..2 {
                disk::with(i, |d| {
                    let at = (PART + OFFSET) * 512;
                    invariant!(d.durable.bytes(at, bytes) == vec![92; bytes], "second kick overtook first");
                    invariant!(d.durable.bytes(at + bytes as u64, bytes) == vec![91; bytes], "flush missed slot");
                });
            }
        }
        48 => {
            // More requests than either physical queue has room for.
            let issued = counters().0;
            sched::sleep_ns(1_000_000);
            for k in 0..depth {
                q.start(k, false, ((k % 4) * bytes) as u64, bytes).unwrap();
            }
            drain(&q, depth);
            invariant!(counters().0 == issued + depth, "deep queue handed to worker");
            for k in 0..depth {
                invariant!(q.lend(k).unwrap().iter().all(|v| *v == 42 + (k % 4) as u8), "wrong read tag");
            }
        }
        49 => {
            // The first write is direct. The second must wait for it,
            // then the worker should return ownership to this queue.
            let (issued, _) = counters();
            sched::sleep_ns(1_000_000);
            for k in 0..2 {
                q.lend(k).unwrap().fill(42 + k as u8);
                q.start(k, true, 0, bytes).unwrap();
            }
            drain(&q, 2);
            invariant!(counters().0 == issued + 2, "queue did not regain direct dispatch");
            for i in 0..2 {
                disk::with(i, |d| invariant!(d.current.bytes((PART + OFFSET) * 512, bytes)
                    == vec![43; bytes], "overlapping write lost after resuming"));
            }
        }
        _ => unreachable!(),
    }
}

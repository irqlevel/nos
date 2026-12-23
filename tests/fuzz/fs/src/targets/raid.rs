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

pub fn raid(r: &mut Input) {
    let mirror = r.u8() & 1 == 1;
    let scenario = r.u8() % 20;
    let solo = scenario == 11;
    let first = (r.u8() & 1) as usize;
    for slot in 0..if solo { 1 } else { 2 } {
        let media = image(first ^ slot, mirror, scenario, r);
        let mut d = Disk::new(["vda", "vdb"][slot], 512, 512, media);
        d.volatile = true;
        disk::insert(slot, d);
        disk::register(slot).unwrap();
    }
    block::rust_partitions_probe();
    for name in ["vda", "vda1"] {
        let dev = block::Disk::open(name).unwrap();
        invariant!(block::claim_as(dev.handle(), c"raw").is_err(), "direct claim of {}", name);
    }
    let mut params = machine::params();
    params.cmdline = format!("raid={},{} raidgen=1234567890abcdef", u8::from(mirror), "11".repeat(16)).into_bytes();
    machine::set_params(params);
    let result = block::raid::boot();
    if scenario == 9 { return; }
    if (1..=8).contains(&scenario) || solo && !mirror || scenario == 16 && mirror {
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
    block::raid::shutdown();
}

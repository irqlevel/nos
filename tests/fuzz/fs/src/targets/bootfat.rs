//! Sparse FAT32 ESP with two immutable FATs, independent address checks
//! and a fragmented first slot. Never let a mutated map write metadata.
use bootfat::{Device, File, Result, Volume, ENV_BYTES, SLOT_BYTES, image, state::{self, State}};
use crate::Input;

const GEN: &[u8; 16] = b"0123456789abcdef";
const DATA: usize = 32 + 2 * 512;
const SECTORS: u64 = (DATA + 65526 * 4) as u64;
const END: u32 = 0x0fff_ffff;
const SLOT: usize = SLOT_BYTES / 2048;

struct Media {
    raw: Vec<u8>,
    writes: Vec<(usize, usize)>,
    fail: bool,
}

impl Device for Media {
    fn sectors(&self) -> u64 { SECTORS }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<()> {
        assert!(sector + (buf.len() / 512) as u64 <= SECTORS);
        assert!(buf.len() <= 4096 && buf.len() % 512 == 0);
        let at = sector as usize * 512;
        if let Some(data) = self.raw.get(at..at + buf.len()) { buf.copy_from_slice(data); }
        else { buf.fill(0); }
        Ok(())
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<()> {
        assert!(sector >= (DATA + 16) as u64 && sector + (buf.len()/512) as u64 <= SECTORS);
        assert!(buf.len() <= 4096 && buf.len() % 512 == 0);
        if self.fail { return Err("failed write"); }
        self.writes.push((sector as usize, buf.len()));
        Ok(())
    }
    fn flush(&mut self) -> Result<()> { Ok(()) }
}

fn entry(raw: &mut [u8], dir: usize, n: usize, name: &[u8; 11], cluster: usize, len: usize) {
    let at = (DATA + (dir - 2) * 4) * 512 + 32 * n;
    raw[at..at + 11].copy_from_slice(name);
    raw[at + 11] = if len == 0 { 16 } else { 32 };
    raw[at + 26..at + 28].copy_from_slice(&(cluster as u16).to_le_bytes());
    raw[at + 28..at + 32].copy_from_slice(&(len as u32).to_le_bytes());
}

fn link(raw: &mut [u8], cluster: usize, next: u32) {
    for fat in [32, 544] {
        let at = fat * 512 + cluster * 4;
        raw[at..at + 4].copy_from_slice(&next.to_le_bytes());
    }
}

fn fixture() -> Media {
    let mut raw = {
        let _guard = crate::machine::heap::lift_ceiling();
        vec![0; (DATA + 16) * 512]
    };
    raw[11..14].copy_from_slice(&[0, 2, 4]);
    raw[14] = 32;
    raw[16] = 2;
    raw[32..36].copy_from_slice(&(SECTORS as u32).to_le_bytes());
    raw[36..40].copy_from_slice(&512u32.to_le_bytes());
    raw[44] = 2;
    raw[66] = 0x29;
    raw[71..82].copy_from_slice(b"NOS-EFI    ");
    raw[510..512].copy_from_slice(&[0x55, 0xaa]);
    for i in 0..=5 { link(&mut raw, i, END); }
    entry(&mut raw, 2, 0, b"NOSCTL     ", 3, 0);
    entry(&mut raw, 3, 0, b"01234567   ", 4, 0);
    entry(&mut raw, 4, 0, b"89ABCDEF   ", 5, 0);
    for (i, name) in [b"A       ELF", b"B       ELF"].into_iter().enumerate() {
        let base = 6 + i * SLOT;
        entry(&mut raw, 5, i, name, base, SLOT_BYTES);
        for c in base..base + SLOT - 1 { link(&mut raw, c, c as u32 + 1); }
        link(&mut raw, base + SLOT - 1, END);
    }
    link(&mut raw, 6, 8);
    link(&mut raw, 8, 7);
    link(&mut raw, 7, 9);
    for (i, name) in [b"SLOTS   ENV", b"ONCE    ENV"].into_iter().enumerate() {
        let c = 6 + 2 * SLOT + i;
        entry(&mut raw, 5, 2 + i, name, c, ENV_BYTES);
        link(&mut raw, c, END);
    }
    Media { raw, writes: Vec::new(), fail: false }
}

impl Device for &mut Media {
    fn sectors(&self) -> u64 { SECTORS }
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<()> { (**self).read(at, buf) }
    fn write(&mut self, at: u64, buf: &[u8]) -> Result<()> { (**self).write(at, buf) }
    fn flush(&mut self) -> Result<()> { Ok(()) }
}

pub fn test(r: &mut Input) {
    let byte = r.below(image::HEADER as u64) as usize;
    let mask = r.u8();
    check_image(byte, mask);
    let mut m = fixture();
    match r.u8() % 8 {
        0 => {
            let mut vol = Volume::open(&mut m, GEN).unwrap();
            vol.write(File::A, 0, &[17; 4096]).unwrap();
            assert!(vol.write(File::A, SLOT_BYTES, &[0; 512]).is_err());
            assert!(vol.write(File::B, 1, &[0; 512]).is_err());
            assert_eq!(m.writes, [(DATA + 16, 2048), (DATA + 24, 2048)]);
        }
        1 => {
            link(&mut m.raw, 7, 6);
            assert!(Volume::open(m, GEN).is_err());
        }
        2 => {
            entry(&mut m.raw, 5, 4, b"OTHER   BIN", 6 + SLOT - 1, 2048);
            assert!(Volume::open(m, GEN).is_err());
        }
        3 => {
            m.raw[32 * 512 + 9 * 4] ^= 1;
            assert!(Volume::open(m, GEN).is_err());
        }
        4 => {
            m.fail = true;
            let mut vol = Volume::open(m, GEN).unwrap();
            assert!(vol.write(File::Once, 0, &[0; 512]).is_err());
        }
        _ => {
            while r.more() {
                let base = r.pick(&[0, 32 * 512, DATA * 512, (DATA + 12) * 512]);
                m.raw[base + r.below(512) as usize] ^= r.u8();
            }
            if let Ok(mut vol) = Volume::open(&mut m, GEN) {
                vol.write(File::A, 0, &[0; 512]).unwrap();
            }
        }
    }
    let mut env = [0; ENV_BYTES];
    use bootfat::state::Release;
    for bad in ["", "..", "/", "-bad", "a.ko", "1/b", "a b", "a\nother=bad", "$var", "a#"] {
        assert!(Release::parse(bad).is_err());
    }
    let first = Release::parse("v0.1.0").unwrap();
    let second = Release::parse("v0.2.0+build").unwrap();
    let third = Release::parse("v0.3.0").unwrap();
    let one = State::EMPTY.stage_version(1024, first).unwrap().commit('a', true).unwrap();
    let two = one.stage_version(2048, second).unwrap().commit('b', true).unwrap();
    let three = two.stage_version(4096, third).unwrap();
    assert!(three.references(first) && three.references(second) && three.references(third));
    assert!(three.restore().is_err());
    three.encode(&mut env, "id", "gen").unwrap();
    assert_eq!(State::parse(&env, "id", "gen"), Ok(three));
    assert!(env[512..].iter().all(|&b| b == b'#'));
    let expired = three.cancel();
    assert!(!expired.references(third));
    let restored = expired.stage_version(1024, first).unwrap().restore().unwrap();
    assert_eq!(restored.version(restored.active), first);
    assert_eq!(restored.version(restored.previous), second);
    let after = three.commit('a', true).unwrap();
    assert!(!after.references(first));
    assert_eq!(after.version(after.previous), second);
    let j = r.below(512) as usize;
    env[j] ^= r.u8();
    let _ = State::parse(&env, "id", "gen");
    let _ = bootfat::release::Manifest::parse(&env);
    let a = State::EMPTY.stage(65536).unwrap();
    assert!(a.commit('a', false).is_err());
    assert!(a.commit('b', true).is_err());
    let committed = a.commit('a', true).unwrap();
    let back = committed.rollback().unwrap().stage(65536).unwrap();
    assert_eq!((back.previous, back.staged), ('a', 'b'));
    state::set_once(&mut env, 'a').unwrap();
    assert_eq!(state::once(&env), Ok('a'));
    env[ENV_BYTES - 1] = 0;
    assert!(state::once(&env).is_err());
    let b = committed.stage(65537).unwrap().commit('b', true).unwrap();
    assert_eq!(b.rollback().unwrap().active, 'a');
    assert_eq!(b.prepare().0.previous, '-');
    b.encode(&mut env, "id", "gen").unwrap();
    assert_eq!(State::parse(&env, "id", "gen"), Ok(b));
    assert!(State::parse(&env, "other", "gen").is_err());
    env[ENV_BYTES - 1] = 0;
    assert!(State::parse(&env, "id", "gen").is_err());
    for failed in [0, 1] {
        let mut disk = [a; 2];
        let mut order = Vec::new();
        let result = state::publish_pair(disk, committed, |i, selector| {
            order.push(i);
            disk[i] = selector;
            if failed == i && selector == committed { Err("flush failure") } else { Ok(()) }
        });
        assert_eq!(result, Err("flush failure"));
        assert_eq!(order[0], 1);
        assert_eq!(disk, [a; 2]);
    }
}

fn check_image(byte: usize, mask: u8) {
    let mut b = vec![0; image::HEADER];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    b[16] = 2;
    b[18] = 62;
    b[20] = 1;
    b[24] = 64;
    b[32] = 64;
    b[52] = 64;
    b[54] = 56;
    b[56] = 1;
    b[64] = 1;
    b[68] = 5;
    b[96] = 128;
    b[104] = 128;
    let magic = 0xe85250d6u32;
    b[128..132].copy_from_slice(&magic.to_le_bytes());
    b[136] = 24;
    b[140..144].copy_from_slice(&(magic + 24).wrapping_neg().to_le_bytes());
    b[148] = 8;
    let mut tail = [0; image::FOOTER];
    tail[..8].copy_from_slice(b"NOSBOOT1");
    tail[8..72].fill(b'f');
    tail[72..80].copy_from_slice(&(image::HEADER as u64).to_le_bytes());
    let size = image::HEADER + image::FOOTER;
    let valid = |b: &[u8], tail: &[u8]| image::validate(b, size, tail, &[b'f'; 64]);
    valid(&b, &tail).unwrap();
    tail[8] ^= 1;
    assert_eq!(valid(&b, &tail), Err("module ABI mismatch"));
    tail[8] ^= 1;
    b[140] ^= 1;
    assert!(valid(&b, &tail).is_err());
    b[140] ^= 1;
    b[byte] ^= mask;
    let _ = valid(&b, &tail);
}

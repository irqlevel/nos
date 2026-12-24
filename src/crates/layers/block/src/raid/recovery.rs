//! Copy a bounded run or compare one page under the same sleeping mutex as
//! foreground writes. A recovering member takes writes but serves no reads.
use super::{Array, Drive, State, BYTES, SECTOR, Result};
use kcore::klog;
use kcore::dma::DmaBuffer;

#[derive(Clone, Copy, Debug)]
pub(super) enum Job {
    Rebuild { target: usize, at: u64 },
    Check { at: u64 },
}

const CHECKPOINT: u64 = 64 * 1024 * 1024 / SECTOR as u64;

impl Drive {
    pub(super) fn save(&mut self) -> bool {
        let n = self.record.encoded_len();
        self.port.flush() && self.port.write(mdraid::SUPER, &self.raw.as_slice()[..n], true)
    }
}

impl State {
    fn pair(&mut self, target: usize) -> Result<(&mut Drive, &mut Drive)> {
        let [Some(a), Some(b)] = &mut self.drives else { return Err("missing drive") };
        Ok(if target == 1 { (a, b) } else { (b, a) })
    }

    pub(super) fn checkpoint(&mut self, target: usize, at: u64) -> Result<()> {
        if let Some(map) = &self.map {
            map.copy_to(self.drives[target].as_mut().ok_or("missing target")?)?;
        }
        let (src, dst) = self.pair(target)?;
        if !src.active || dst.active || !src.port.flush() { return Err("cannot flush source"); }
        dst.record.checkpoint(dst.raw.as_mut_slice(), &src.record, at)?;
        if !dst.save() { return Err("cannot save recovery offset"); }
        Ok(())
    }

    pub(super) fn rebuild(&mut self, target: usize) -> Result<()> {
        if self.job.is_some() || self.failed || !self.writable || self.active() != 1 {
            return Err("need an idle degraded mirror");
        }
        let (src, dst) = self.pair(target)?;
        if !src.active || dst.active || src.record.events < dst.record.events {
            return Err("not an excluded target");
        }
        if !self.persist(false) { return Err("cannot isolate rebuild target"); }
        self.checkpoint(target, 0)?;
        let (src, dst) = self.pair(target)?;
        src.record.track_target(src.raw.as_mut_slice(), &dst.record)?;
        if !src.save() { self.stop(); return Err("cannot publish recovery role"); }
        self.job = Some(Job::Rebuild { target, at: 0 });
        Ok(())
    }

    /// The target is never a fallback for a failed source. If a target
    /// misses even one foreground write, invalidate its checkpoint.
    pub(super) fn shadow(&mut self, mut io: impl FnMut(&mut Drive) -> bool) -> bool {
        let Some(Job::Rebuild { target, .. }) = self.job else { return true };
        if self.drives[target].as_mut().is_some_and(&mut io) { return true; }
        self.abandon("target I/O failed");
        self.persist(false)
    }

    pub(super) fn abandon(&mut self, reason: &'static str) {
        klog!(0, "raid1: {:?} stopped: {}", self.job, reason);
        self.job = None;
        self.last = reason;
    }

    fn copy(&mut self, target: usize, at: u64, buf: &mut [u8]) -> Result<()> {
        let (src, dst) = self.pair(target)?;
        if !src.active || dst.active { return Err("membership changed"); }
        if !src.port.read(src.record.offset + at, buf) {
            self.stop();
            return Err("source read failed");
        }
        if !dst.port.write(dst.record.offset + at, buf, false) { return Err("target write failed"); }
        Ok(())
    }

    fn promote(&mut self, target: usize, end: u64) -> Result<()> {
        self.checkpoint(target, end)?;
        if let Some(map) = &mut self.map {
            let Some(events) = self.drives[1 - target].as_ref().and_then(|d| d.record.events.checked_add(1))
                else { return Err("MD events exhausted") };
            map.advance(events, false);
            for drive in self.drives.iter_mut().flatten() {
                if !map.stamp(drive) { return Err("cannot publish recovery bitmap"); }
            }
        }
        let (src, dst) = self.pair(target)?;
        let old = src.record;
        let peer = dst.record;
        dst.record.join(dst.raw.as_mut_slice(), &old)?;
        if !dst.save() {
            // The final header may have landed. Advance the source past
            // it without checkpointing a possibly promoted peer.
            self.job = None;
            self.persist(false);
            self.persist(false);
            return Err("cannot promote replacement");
        }
        if src.record.join(src.raw.as_mut_slice(), &peer).is_err() || !src.save() {
            self.stop();
            return Err("cannot commit membership");
        }
        dst.active = true;
        self.dirty = true;
        Ok(())
    }

    fn step(&mut self, job: Job, capacity: u64, page: &mut [u8]) -> Result<()> {
        if self.failed || !self.writable { return Err("array stopped"); }
        let at = match job { Job::Rebuild { at, .. } | Job::Check { at } => at };
        let limit = match job {
            Job::Check { .. } => BYTES,
            Job::Rebuild { .. } => self.transfer_limit().min(page.len()),
        };
        let next = at + (capacity - at).min((limit / SECTOR) as u64);
        let len = (next - at) as usize * SECTOR;
        match job {
            Job::Rebuild { target, .. } => {
                if !self.dirty && !self.persist(false) { return Err("cannot start recovery"); }
                if self.job.is_none() { return Err("recovery target lost"); }
                if len > 0 { self.copy(target, at, &mut page[..len])?; }
                if next == capacity {
                    self.promote(target, next)?;
                } else {
                    // Only a clean stop can certify that foreground writes
                    // to the prefix reached both disks, including for Linux.
                    if next % CHECKPOINT == 0 && !self.shadow(|d| d.port.flush()) {
                        return Err("recovery flush failed");
                    }
                    if self.job.is_none() { return Err("recovery target lost"); }
                    self.job = Some(Job::Rebuild { target, at: next });
                }
            }
            Job::Check { .. } => {
                let (a, b) = page.split_at_mut(BYTES);
                let (left, right) = self.pair(1)?;
                if !left.active || !right.active { return Err("membership changed"); }
                if !left.port.read(left.record.offset + at, &mut a[..len]) {
                    left.active = false;
                    self.persist(false);
                    return Err("check read failed");
                }
                if !right.port.read(right.record.offset + at, &mut b[..len]) {
                    right.active = false;
                    self.persist(false);
                    return Err("check read failed");
                }
                if a[..len] != b[..len] {
                    if !self.intent(at, len) { klog!(0, "raid1: cannot record scrub mismatch"); }
                    self.stop();
                    return Err("copies differ, no automatic repair");
                }
                self.job = Some(Job::Check { at: next });
            }
        }
        if next == capacity {
            self.job = None;
            self.last = "complete";
            klog!(0, "raid1: {:?} complete", job);
        }
        Ok(())
    }
}

impl Array {
    pub(super) fn background(&self, page: &mut DmaBuffer) -> bool {
        let mut state = self.state.lock();
        let Some(job) = state.job else { return false };
        if let Err(why) = state.step(job, self.capacity, page.as_mut_slice()) {
            let fence = matches!(state.job, Some(Job::Rebuild { .. })) && !state.failed;
            state.abandon(why);
            if fence && !state.persist(false) { klog!(0, "raid1: cannot fence recovery target"); }
        }
        state.job.is_some()
    }
}

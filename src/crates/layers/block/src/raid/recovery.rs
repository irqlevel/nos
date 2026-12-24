//! Copy or compare at most one page under the same sleeping mutex as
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

    fn abandon(&mut self, reason: &'static str) {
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
        if let Some(map) = &self.map {
            map.copy_to(self.drives[target].as_mut().ok_or("missing target")?)?;
        }
        self.checkpoint(target, end)?;
        let (src, dst) = self.pair(target)?;
        let old = src.record;
        let peer = dst.record;
        dst.record.join(dst.raw.as_mut_slice(), &old)?;
        if !dst.save() {
            // The final header may have landed. Advance the source past it.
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
        if matches!(job, Job::Check { .. })
            && self.map.as_ref().is_some_and(|m| !m.check(&mut self.drives, at, page)) {
            self.stop();
            return Err("mirror bitmap differs or cannot be read");
        }
        let hole = self.map.as_ref().is_some_and(|m| at < capacity && !m.initialized(at));
        let next = if hole {
            // Foreground first writes include the entire region on the
            // shadow too, even when it is behind this cursor.
            let mut end = at + mdraid::REGION - at % mdraid::REGION;
            while end < capacity && end % CHECKPOINT != 0 && end % (mdraid::PER_PAGE * mdraid::REGION) != 0
                && self.map.as_ref().is_some_and(|m| !m.initialized(end)) {
                end += mdraid::REGION;
            }
            end
        } else { at + (capacity - at).min((BYTES / SECTOR) as u64) };
        let (a, b) = page.split_at_mut(BYTES);
        let len = if hole { 0 } else { (next - at) as usize * SECTOR };
        match job {
            Job::Rebuild { target, .. } => {
                if !self.dirty && !self.persist(false) { return Err("cannot start recovery"); }
                if len > 0 { self.copy(target, at, &mut a[..len])?; }
                if next == capacity {
                    self.promote(target, next)?;
                } else {
                    if next % CHECKPOINT == 0 { self.checkpoint(target, next)?; }
                    self.job = Some(Job::Rebuild { target, at: next });
                }
            }
            Job::Check { .. } if hole => self.job = Some(Job::Check { at: next }),
            Job::Check { .. } => {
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
                    // Keep the mismatch in the next boot's compare set.
                    if !self.intent(at) { klog!(0, "raid1: cannot record scrub mismatch"); }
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
            state.abandon(why);
        }
        state.job.is_some()
    }
}

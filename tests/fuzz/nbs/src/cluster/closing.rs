//! Close races driven through the client's wire interface. Keep these
//! schedules independent of changes to the random repair campaign.
use super::{Ask, Asking, Bufs, ChunkRef, CsAnswer, Epoch, Out, Phase, Refusal, Reply, Request, Said, Saying, Session,
            To, UserOp};
use nbswire::{Op, Place, ReplicaState};

struct Driver {
    s: Session,
    bufs: Bufs,
    out: Vec<Out>,
    now: u64,
}

fn map(version: u32, third: u32) -> Said {
    let chunk = ChunkRef { chunk: 9, incarnation: 1, epoch: Epoch { set: 1, version } };
    let place = Place { chunk, cs: [1, 2, third], replicas: [ReplicaState::Active; 3], joiner: None, shared: false };
    Said::Map { volume: 1, size_mib: 4, places: 1, index: u64::from(version) + 1, from: 0, map: vec![place],
                hosts: vec![(1, "a".into()), (2, "b".into()), (third, "c".into())] }
}

impl Driver {
    fn mds(&mut self, said: Said) -> Result<(), String> {
        let id = self.out.iter().find_map(|o| {
            let Out::Send { to: To::Mds, id, bytes } = o else { return None };
            matches!((&said, Asking::decode(bytes)?.ask),
                     (Said::Attached { .. }, Ask::Attach { .. }) | (Said::Map { .. }, Ask::Map { .. })
                     | (Said::Down { .. }, Ask::Down { cs: 3, .. })).then_some(*id)
        }).ok_or_else(|| format!("no request for {:?}: {}", said, self.s.report()))?;
        self.out.retain(|o| !matches!(o, Out::Send { to: To::Mds, id: n, .. } if *n == id));
        self.s.on_mds(&Saying { id, said }.encode(), self.now, &mut self.bufs, &mut self.out);
        Ok(())
    }

    fn request(&self, cs: u32, matches: fn(&Op<'_>) -> bool) -> Option<u64> {
        self.out.iter().find_map(|o| {
            let Out::Send { to: To::Cs(at), id, bytes } = o else { return None };
            (*at == cs && matches(&Request::decode(bytes)?.op)).then_some(*id)
        })
    }

    fn answer(&mut self, cs: u32, test: fn(&Op<'_>) -> bool, reply: Reply<'_>) -> Result<(), String> {
        let id = self.request(cs, test).ok_or_else(|| format!("missing request to cs {}: {}", cs, self.s.report()))?;
        self.out.retain(|o| !matches!(o, Out::Send { to: To::Cs(_), id: n, .. } if *n == id));
        self.s.on_cs(&CsAnswer { id, reply }.encode(), self.now, &mut self.bufs, &mut self.out);
        Ok(())
    }

    fn tick(&mut self, ns: u64) {
        self.now += ns;
        self.s.tick(self.now, &mut self.bufs, &mut self.out);
    }

    fn write(&mut self, tag: u64) -> Result<(), String> {
        self.bufs.0.insert(tag, vec![tag as u8; 4096]);
        self.s.submit(UserOp::Write { tag, offset: 0, len: 4096 }, self.now, &mut self.bufs, &mut self.out);
        for cs in 1..=3 {
            self.answer(cs, |op| matches!(op, Op::Write { .. }), Reply::Done)?;
        }
        if !self.out.contains(&Out::Done { tag, ok: true }) {
            return Err(format!("write {} did not complete", tag));
        }
        Ok(())
    }

    fn closing() -> Result<Self, String> {
        let mut d = Self { s: Session::new("disk", "a", true, false, 1),
                           bufs: Bufs::default(), out: Vec::new(), now: 1 };
        d.s.start(d.now, &mut d.out);
        d.mds(Said::Attached { generation: 1, index: 1, first: true })?;
        d.mds(map(1, 3))?;
        for cs in 1..=3 {
            d.answer(cs, |op| matches!(op, Op::Fence { .. }), Reply::Fenced { generation: 1 })?;
        }
        for cs in 1..=3 {
            d.answer(cs, |op| matches!(op, Op::Held { .. }), Reply::Held(Vec::new()))?;
        }
        if d.s.phase() != &Phase::Serving {
            return Err(format!("writer did not start: {}", d.s.report()));
        }
        d.write(1)?;
        d.s.submit(UserOp::Close { tag: 2 }, d.now, &mut d.bufs, &mut d.out);
        for cs in 1..=3 {
            d.answer(cs, |op| matches!(op, Op::Flush), Reply::Done)?;
        }
        Ok(d)
    }
}

fn close(op: &Op<'_>) -> bool {
    matches!(op, Op::Close { .. })
}

pub(super) fn check() -> Result<(), String> {
    // Replica 3 stops answering while a close is in flight. Its
    // replacement may have copied the open mark before promotion.
    let mut d = Driver::closing()?;
    for cs in 1..=2 {
        d.answer(cs, close, Reply::Closed(true))?;
    }
    d.tick(nbsclient::SILENT_NS + 1);
    d.mds(Said::Down { version: 2, index: 3 })?;
    if d.out.contains(&Out::Done { tag: 2, ok: true }) {
        return Err("close completed before reading the replacement map".into());
    }
    d.mds(map(3, 4))?;
    for cs in [1, 2, 4] {
        d.answer(cs, close, Reply::Closed(true))?;
    }
    if !d.out.contains(&Out::Done { tag: 2, ok: true }) {
        return Err("replacement acknowledged the close but it never completed".into());
    }

    // One close waits for a new map, the other replies are delayed.
    // A later write reopens the place. Neither path may resend the close.
    let mut d = Driver::closing()?;
    d.answer(1, close, Reply::Refused(Refusal::NotTheMap))?;
    d.out.retain(|o| !matches!(o, Out::Send { to: To::Cs(_), .. }));
    d.now += 1;
    d.write(3)?;
    d.mds(map(1, 3))?;
    d.tick(nbsclient::RESEND_NS + 1);
    if (1..=3).any(|cs| d.request(cs, close).is_some()) {
        return Err("old close sent again over a new write".into());
    }

    // Answer a retried close before its fence. The stop has to wait for
    // the fence response before it asks the metadata service to detach.
    let mut d = Driver::closing()?;
    d.s.stop(3, d.now, &mut d.bufs, &mut d.out);
    d.answer(1, close, Reply::Refused(Refusal::NotFenced { generation: 0 }))?;
    for cs in 1..=3 {
        d.answer(cs, close, Reply::Closed(true))?;
    }
    let detaching = |o: &Out| matches!(o, Out::Send { to: To::Mds, bytes, .. }
        if matches!(Asking::decode(bytes).map(|a| a.ask), Some(Ask::Detach { .. })));
    if d.out.iter().any(detaching) {
        return Err("stop detached with the retried fence outstanding".into());
    }
    d.answer(1, |op| matches!(op, Op::Fence { .. }), Reply::Fenced { generation: 1 })?;
    d.tick(1);
    if !d.out.iter().any(detaching) {
        return Err(format!("stop did not detach after the fence: {}", d.s.report()));
    }
    Ok(())
}
